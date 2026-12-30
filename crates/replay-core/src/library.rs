//! Clip library metadata (Favourites + Custom Folders), hidden `.wisp/` sidecar layout,
//! automatic legacy-folder migration, and storage retention cleanup.
//!
//! Layout inside `<clips_dir>`:
//! - `<clips_dir>/<clip>.mp4` — user-facing video clips
//! - `<clips_dir>/Screenshots/shot_*.png` — user-facing screenshots
//! - `<clips_dir>/.wisp/` — hidden metadata root (`FILE_ATTRIBUTE_HIDDEN` on Windows):
//!   - `library.toml` — favourites, custom folders, and per-clip game/VRF metadata
//!   - `bookmarks/<stem>.bookmarks.toml` — per-clip timeline bookmarks
//!   - `sidecars/<stem>.wisp.json` — open `wisp-ipc` sidecars & QPC clock anchors
//!   - `audio/<stem>.audio.json` — 7-track audio capture manifests for post-save remix
//!
//! Legacy root files (`.wisp-library.toml`, `.replay-library.toml`, `<stem>.bookmarks.toml`,
//! `<stem>.wisp.json`, `<stem>.mp4.audio.json`) remain readable as transparent fallbacks and are
//! migrated safely into `.wisp/` by [`migrate_clips_directory`].

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Hidden metadata directory stored inside the configured clips directory.
pub const WISP_METADATA_DIR: &str = wisp_ipc::WISP_METADATA_DIR_NAME;
/// Layout version marker written inside `<clips_dir>/.wisp/` once legacy migration finishes
/// cleanly with zero remaining conflicts or failed operations.
pub const WISP_LAYOUT_MARKER_FILENAME: &str = ".layout-v1";
const SAME_FILE_FIRST_PROBE_BYTES: usize = 4 * 1024;
const SAME_FILE_CHUNK_BYTES: usize = 64 * 1024;
static MIGRATION_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
/// Library metadata filename stored inside `<clips_dir>/.wisp/`.
pub const LIBRARY_META_FILENAME: &str = "library.toml";
/// Previous root-level library metadata filename (transparently read and migrated).
pub const LEGACY_WISP_LIBRARY_META_FILENAME: &str = ".wisp-library.toml";
const LEGACY_REPLAY_LIBRARY_META_FILENAME: &str = ".replay-library.toml";
/// Subdirectory inside `<clips_dir>/.wisp/` storing per-clip `.bookmarks.toml` files.
pub const BOOKMARKS_SUBDIR: &str = "bookmarks";
/// Subdirectory inside `<clips_dir>/.wisp/` storing per-clip `.audio.json` capture manifests.
pub const AUDIO_MANIFESTS_SUBDIR: &str = "audio";

fn clip_parent_dir(clip_path: &Path) -> &Path {
    match clip_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn clip_stem(clip_path: &Path) -> String {
    clip_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string())
}

/// Canonical `<clips_dir>/.wisp` metadata directory path.
#[must_use]
pub fn wisp_metadata_dir(clips_dir: &Path) -> PathBuf {
    clips_dir.join(WISP_METADATA_DIR)
}

/// Canonical `<clips_dir>/.wisp/.layout-v1` marker path.
#[must_use]
pub fn wisp_layout_marker_path(clips_dir: &Path) -> PathBuf {
    wisp_metadata_dir(clips_dir).join(WISP_LAYOUT_MARKER_FILENAME)
}

/// Canonical `<clips_dir>/.wisp/library.toml` path.
#[must_use]
pub fn library_meta_path(clips_dir: &Path) -> PathBuf {
    wisp_metadata_dir(clips_dir).join(LIBRARY_META_FILENAME)
}

/// Canonical `<clips_dir>/.wisp/bookmarks/<stem>.bookmarks.toml` sidecar path for a clip.
#[must_use]
pub fn bookmarks_sidecar_path(clip_path: &Path) -> PathBuf {
    let parent = clip_parent_dir(clip_path);
    let stem = clip_stem(clip_path);
    wisp_metadata_dir(parent)
        .join(BOOKMARKS_SUBDIR)
        .join(format!("{stem}.bookmarks.toml"))
}

/// Legacy root `<clips_dir>/<stem>.bookmarks.toml` sidecar path beside a clip `.mp4`.
#[must_use]
pub fn legacy_bookmarks_sidecar_path(clip_path: &Path) -> PathBuf {
    let parent = clip_parent_dir(clip_path);
    let stem = clip_stem(clip_path);
    parent.join(format!("{stem}.bookmarks.toml"))
}

/// Locate an existing bookmarks sidecar for `clip_path`, checking canonical
/// `.wisp/bookmarks/<stem>.bookmarks.toml` first and falling back to legacy `<stem>.bookmarks.toml`.
#[must_use]
pub fn find_bookmarks_sidecar_path(clip_path: &Path) -> Option<PathBuf> {
    let canonical = bookmarks_sidecar_path(clip_path);
    if canonical.is_file() {
        return Some(canonical);
    }
    let legacy = legacy_bookmarks_sidecar_path(clip_path);
    legacy.is_file().then_some(legacy)
}

/// Remove all canonical (`.wisp/...`) and legacy root sidecar files associated with `clip_path`
/// (bookmarks, `.wisp.json` open sidecar, and `.audio.json` capture manifest).
pub fn remove_clip_sidecars(clip_path: &Path) {
    let candidates = [
        bookmarks_sidecar_path(clip_path),
        legacy_bookmarks_sidecar_path(clip_path),
        crate::audio_manifest_sidecar_path(clip_path),
        crate::legacy_audio_manifest_sidecar_path(clip_path),
        crate::legacy_stem_audio_manifest_sidecar_path(clip_path),
        wisp_ipc::clip_sidecar_path(clip_path),
        wisp_ipc::legacy_clip_sidecar_path(clip_path),
    ];
    for candidate in candidates {
        let _ = fs::remove_file(candidate);
    }
}

/// Generate a non-colliding sibling output path `<stem>_<suffix>.<ext>`,
/// `<stem>_<suffix><idx_sep>2.<ext>`, ... in the same directory as `src`.
#[must_use]
pub fn unique_derived_path_with_ext(src: &Path, suffix: &str, idx_sep: &str, ext: &str) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string());
    let ext = ext.trim_start_matches('.');
    let first = parent.join(format!("{stem}_{suffix}.{ext}"));
    if !first.exists() {
        return first;
    }
    for idx in 2..=9999_u32 {
        let candidate = parent.join(format!("{stem}_{suffix}{idx_sep}{idx}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}_{suffix}_copy.{ext}"))
}

/// Build a unique non-destructive `<stem>_<suffix>[<idx_sep><n>].mp4` path beside `src`.
#[must_use]
pub fn unique_derived_clip_path(src: &Path, suffix: &str, idx_sep: &str) -> PathBuf {
    unique_derived_path_with_ext(src, suffix, idx_sep, "mp4")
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
/// inside `<clips_dir>/.wisp/library.toml`.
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

fn ascii_lower_cow(s: &str) -> Cow<'_, str> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(s.to_ascii_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

#[derive(Clone, Debug, Default)]
struct LibraryMetadataIndex {
    favourites_lower: HashSet<String>,
    clip_to_folder: HashMap<String, String>,
    clip_key_lower: HashMap<String, String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LibraryMetadataRaw {
    favourites: Vec<String>,
    folders: Vec<CustomFolder>,
    clips: BTreeMap<String, ClipEventMeta>,
}

impl From<LibraryMetadataRaw> for LibraryMetadata {
    fn from(raw: LibraryMetadataRaw) -> Self {
        let mut meta = Self {
            favourites: raw.favourites,
            folders: raw.folders,
            clips: raw.clips,
            index: LibraryMetadataIndex::default(),
        };
        meta.rebuild_index();
        meta
    }
}

/// Persistent library metadata for a clips folder (favourites + custom folders + clip event tags).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(from = "LibraryMetadataRaw")]
pub struct LibraryMetadata {
    /// Clip filenames starred as Favourites (strictly protected from auto-cleanup retention).
    pub favourites: Vec<String>,
    /// User-created custom folders.
    pub folders: Vec<CustomFolder>,
    /// Per-clip game-event metadata & `.vrf` COPE timeline calibration keyed by clip filename.
    pub clips: BTreeMap<String, ClipEventMeta>,
    #[serde(skip)]
    index: LibraryMetadataIndex,
}

impl PartialEq for LibraryMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.favourites == other.favourites
            && self.folders == other.folders
            && self.clips == other.clips
    }
}

impl Eq for LibraryMetadata {}

impl LibraryMetadata {
    /// Load metadata from `<clips_dir>/.wisp/library.toml` (falling back to legacy root
    /// `.wisp-library.toml` and `.replay-library.toml` if present), returning `Ok(Self::default())`
    /// ONLY when absent (`ErrorKind::NotFound`) and returning an `Err` on transient I/O or TOML
    /// parse failures so callers do not silently overwrite favourites/folders with empty defaults.
    pub fn try_load(clips_dir: &Path) -> io::Result<Self> {
        let candidates = [
            library_meta_path(clips_dir),
            clips_dir.join(LEGACY_WISP_LIBRARY_META_FILENAME),
            clips_dir.join(LEGACY_REPLAY_LIBRARY_META_FILENAME),
        ];
        let mut text = None;
        for candidate in candidates {
            match fs::read_to_string(&candidate) {
                Ok(t) => {
                    text = Some(t);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
        }
        let Some(text) = text else {
            return Ok(Self::default());
        };
        toml::from_str::<Self>(&text).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse library metadata: {e}"),
            )
        })
    }

    /// Load metadata from `<clips_dir>/.wisp/library.toml` (or legacy root metadata), returning
    /// empty defaults if absent or unreadable. Prefer [`Self::try_load`] before mutating and
    /// calling [`Self::save`].
    #[must_use]
    pub fn load(clips_dir: &Path) -> Self {
        Self::try_load(clips_dir).unwrap_or_default()
    }

    /// Persist metadata atomically to `<clips_dir>/.wisp/library.toml` (marking `.wisp` hidden on
    /// Windows). When creating `.wisp/library.toml` for the first time, removes superseded legacy
    /// root `.wisp-library.toml` / `.replay-library.toml` files without disturbing spared conflicts.
    pub fn save(&self, clips_dir: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self)
            .map_err(|e| io::Error::other(format!("serialize library metadata: {e}")))?;
        let target = library_meta_path(clips_dir);
        let existed_before = target.is_file();
        crate::write_bytes_atomic(&target, "tmp", text.as_bytes())?;
        if !existed_before {
            let _ = fs::remove_file(clips_dir.join(LEGACY_WISP_LIBRARY_META_FILENAME));
            let _ = fs::remove_file(clips_dir.join(LEGACY_REPLAY_LIBRARY_META_FILENAME));
        }
        Ok(())
    }

    /// Rebuild internal lowercase lookup indices after any direct field mutation.
    pub fn rebuild_index(&mut self) {
        self.index.favourites_lower.clear();
        self.index.favourites_lower.reserve(self.favourites.len());
        for fav in &self.favourites {
            self.index.favourites_lower.insert(fav.to_ascii_lowercase());
        }

        self.index.clip_to_folder.clear();
        let total_folder_clips: usize = self.folders.iter().map(|f| f.clips.len()).sum();
        self.index.clip_to_folder.reserve(total_folder_clips);
        for folder in &self.folders {
            for clip in &folder.clips {
                self.index
                    .clip_to_folder
                    .entry(clip.to_ascii_lowercase())
                    .or_insert_with(|| folder.id.clone());
            }
        }

        self.index.clip_key_lower.clear();
        self.index.clip_key_lower.reserve(self.clips.len());
        for key in self.clips.keys() {
            self.index
                .clip_key_lower
                .entry(key.to_ascii_lowercase())
                .or_insert_with(|| key.clone());
        }
    }

    /// True if `filename` is currently starred as a Favourite.
    #[must_use]
    pub fn is_favourite(&self, filename: &str) -> bool {
        let lower = ascii_lower_cow(filename);
        self.index.favourites_lower.contains(lower.as_ref())
    }

    /// Toggle Favourite status for `filename` and return the new starred state.
    pub fn toggle_favourite(&mut self, filename: &str) -> bool {
        let lower = ascii_lower_cow(filename);
        if self.index.favourites_lower.remove(lower.as_ref()) {
            self.favourites
                .retain(|f| !f.eq_ignore_ascii_case(filename));
            false
        } else {
            self.index.favourites_lower.insert(lower.into_owned());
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
        let Some(pos) = self.folders.iter().position(|f| f.id == folder_id) else {
            return false;
        };
        let removed = self.folders.remove(pos);
        for clip in &removed.clips {
            let lower = ascii_lower_cow(clip);
            if self
                .index
                .clip_to_folder
                .get(lower.as_ref())
                .is_some_and(|id| id == folder_id)
            {
                self.index.clip_to_folder.remove(lower.as_ref());
            }
        }
        true
    }

    /// Assign `filename` to `folder_id` (or unassign from all folders when `None`).
    pub fn set_clip_folder(&mut self, filename: &str, folder_id: Option<&str>) {
        let lower = ascii_lower_cow(filename);
        if let Some(prev_id) = self.index.clip_to_folder.remove(lower.as_ref())
            && let Some(folder) = self.folders.iter_mut().find(|f| f.id == prev_id)
        {
            folder.clips.retain(|c| !c.eq_ignore_ascii_case(filename));
        }
        if let Some(target_id) = folder_id
            && let Some(folder) = self.folders.iter_mut().find(|f| f.id == target_id)
        {
            folder.clips.push(filename.to_string());
            self.index
                .clip_to_folder
                .insert(lower.into_owned(), folder.id.clone());
        }
    }

    /// Return the custom folder `id` containing `filename`, if any.
    #[must_use]
    pub fn folder_id_for_clip(&self, filename: &str) -> Option<&str> {
        let lower = ascii_lower_cow(filename);
        self.index
            .clip_to_folder
            .get(lower.as_ref())
            .map(String::as_str)
    }

    /// True if `filename` belongs to the folder `folder_id`.
    #[must_use]
    pub fn clip_in_folder(&self, folder_id: &str, filename: &str) -> bool {
        self.folder_id_for_clip(filename) == Some(folder_id)
    }

    /// Look up stored game-event metadata & `.vrf` calibration for `filename`.
    #[must_use]
    pub fn clip_meta(&self, filename: &str) -> Option<&ClipEventMeta> {
        if let Some(meta) = self.clips.get(filename) {
            return Some(meta);
        }
        let lower = ascii_lower_cow(filename);
        self.index
            .clip_key_lower
            .get(lower.as_ref())
            .and_then(|canonical| self.clips.get(canonical))
    }

    fn resolve_or_insert_clip_key(&mut self, filename: &str) -> String {
        if self.clips.contains_key(filename) {
            return filename.to_string();
        }
        let lower = ascii_lower_cow(filename);
        if let Some(existing) = self.index.clip_key_lower.get(lower.as_ref()) {
            return existing.clone();
        }
        self.index
            .clip_key_lower
            .insert(lower.into_owned(), filename.to_string());
        filename.to_string()
    }

    /// Insert or update game-event metadata for `filename`.
    pub fn set_clip_meta(&mut self, filename: &str, meta: ClipEventMeta) {
        let key = self.resolve_or_insert_clip_key(filename);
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
        let key = self.resolve_or_insert_clip_key(filename);
        let entry = self.clips.entry(key).or_default();
        if match_id.is_some() {
            entry.match_id = match_id;
        }
        entry.vrf_offset_ms = vrf_offset_ms;
        entry.vrf_player_slot = vrf_player_slot;
    }

    /// Remove all favourite, folder, & clip metadata references for a deleted clip filename.
    pub fn remove_clip(&mut self, filename: &str) {
        let lower = ascii_lower_cow(filename);
        if self.index.favourites_lower.remove(lower.as_ref()) {
            self.favourites
                .retain(|f| !f.eq_ignore_ascii_case(filename));
        }
        if let Some(folder_id) = self.index.clip_to_folder.remove(lower.as_ref())
            && let Some(folder) = self.folders.iter_mut().find(|f| f.id == folder_id)
        {
            folder.clips.retain(|c| !c.eq_ignore_ascii_case(filename));
        }
        if let Some(canonical) = self.index.clip_key_lower.remove(lower.as_ref()) {
            self.clips.remove(&canonical);
        } else {
            self.clips.remove(filename);
        }
    }

    /// Batched removal of favourite, folder, & clip metadata references for multiple deleted clips
    /// in a single linear pass over affected vectors instead of `O(K * N)`.
    pub fn remove_clips<I, S>(&mut self, filenames: I)
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut to_remove: HashSet<String> = HashSet::new();
        for name in filenames {
            to_remove.insert(name.as_ref().to_ascii_lowercase());
        }
        if to_remove.is_empty() {
            return;
        }

        let mut fav_dirty = false;
        let mut dirty_folders: HashSet<String> = HashSet::new();
        for lower in &to_remove {
            if self.index.favourites_lower.remove(lower.as_str()) {
                fav_dirty = true;
            }
            if let Some(fid) = self.index.clip_to_folder.remove(lower.as_str()) {
                dirty_folders.insert(fid);
            }
            if let Some(canonical) = self.index.clip_key_lower.remove(lower.as_str()) {
                self.clips.remove(&canonical);
            }
        }

        if fav_dirty {
            self.favourites
                .retain(|f| !to_remove.contains(ascii_lower_cow(f).as_ref()));
        }
        if !dirty_folders.is_empty() {
            for folder in &mut self.folders {
                if dirty_folders.contains(&folder.id) {
                    folder
                        .clips
                        .retain(|c| !to_remove.contains(ascii_lower_cow(c).as_ref()));
                }
            }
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

/// Combined single-pass folder usage and retention preview snapshot for a clips directory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StorageRetentionSnapshot {
    pub clip_count: usize,
    pub total_bytes: u64,
    pub favourite_count: usize,
    pub preview: RetentionReport,
}

enum LoweredFavourites<'a> {
    Borrowed(&'a HashSet<String>),
    Owned(HashSet<String>),
}

impl<'a> LoweredFavourites<'a> {
    fn from_meta(meta: &'a LibraryMetadata) -> Self {
        if meta.index.favourites_lower.is_empty() && !meta.favourites.is_empty() {
            Self::Owned(
                meta.favourites
                    .iter()
                    .map(|f| f.to_ascii_lowercase())
                    .collect(),
            )
        } else {
            Self::Borrowed(&meta.index.favourites_lower)
        }
    }

    fn contains(&self, filename: &str) -> bool {
        let lower = ascii_lower_cow(filename);
        match self {
            Self::Borrowed(set) => set.contains(lower.as_ref()),
            Self::Owned(set) => set.contains(lower.as_ref()),
        }
    }
}

struct ScannedClip {
    path: PathBuf,
    filename: String,
    size_bytes: u64,
    modified: SystemTime,
    is_favourite: bool,
}

#[derive(Clone, Copy)]
struct ScannedClipLight {
    size_bytes: u64,
    modified: SystemTime,
    is_favourite: bool,
}

fn scan_clips_for_retention(clips_dir: &Path, meta: &LibraryMetadata) -> Vec<ScannedClip> {
    let Ok(entries) = fs::read_dir(clips_dir) else {
        return Vec::new();
    };
    let favs = LoweredFavourites::from_meta(meta);
    let mut clips: Vec<ScannedClip> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let os_name = entry.file_name();
            let is_mp4 = Path::new(&os_name)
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
            let filename = os_name.to_string_lossy().into_owned();
            let is_favourite = favs.contains(&filename);
            Some(ScannedClip {
                path: entry.path(),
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

fn plan_retention_light(
    clips: &[ScannedClipLight],
    max_gb: u32,
    max_days: u32,
    now: SystemTime,
    total_bytes: u64,
    favourite_count: usize,
) -> RetentionReport {
    let mut report = RetentionReport {
        scanned_clips: clips.len(),
        protected_favourites: favourite_count,
        remaining_bytes: total_bytes,
        ..Default::default()
    };
    if max_days == 0 && max_gb == 0 {
        return report;
    }

    let mut marked = vec![false; clips.len()];
    let mut remaining_bytes = total_bytes;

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
    report
}

/// Compute folder usage and retention cleanup preview in a single directory scan.
#[must_use]
pub fn compute_storage_retention_snapshot(
    clips_dir: &Path,
    meta: &LibraryMetadata,
    max_gb: u32,
    max_days: u32,
    now: SystemTime,
) -> StorageRetentionSnapshot {
    let Ok(entries) = fs::read_dir(clips_dir) else {
        return StorageRetentionSnapshot::default();
    };
    let favs = LoweredFavourites::from_meta(meta);
    let need_plan = max_gb > 0 || max_days > 0;
    let mut clips: Vec<ScannedClipLight> = Vec::new();
    let mut clip_count = 0_usize;
    let mut total_bytes = 0_u64;
    let mut favourite_count = 0_usize;

    for entry in entries.filter_map(Result::ok) {
        let os_name = entry.file_name();
        let is_mp4 = Path::new(&os_name)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"));
        if !is_mp4 {
            continue;
        }
        let Ok(file_meta) = entry.metadata() else {
            continue;
        };
        if !file_meta.is_file() {
            continue;
        }
        let filename = os_name.to_string_lossy();
        let is_favourite = favs.contains(&filename);
        let size_bytes = file_meta.len();
        clip_count += 1;
        total_bytes = total_bytes.saturating_add(size_bytes);
        if is_favourite {
            favourite_count += 1;
        }
        if need_plan {
            clips.push(ScannedClipLight {
                size_bytes,
                modified: file_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                is_favourite,
            });
        }
    }

    let preview = if need_plan {
        clips.sort_by_key(|c| c.modified);
        plan_retention_light(&clips, max_gb, max_days, now, total_bytes, favourite_count)
    } else {
        RetentionReport {
            scanned_clips: clip_count,
            protected_favourites: favourite_count,
            remaining_bytes: total_bytes,
            ..Default::default()
        }
    };

    StorageRetentionSnapshot {
        clip_count,
        total_bytes,
        favourite_count,
        preview,
    }
}

/// Compute `(clip_count, total_bytes, favourite_count)` across all `.mp4` files in `clips_dir`.
#[must_use]
pub fn compute_clips_folder_usage(clips_dir: &Path, meta: &LibraryMetadata) -> (usize, u64, usize) {
    let snap = compute_storage_retention_snapshot(clips_dir, meta, 0, 0, SystemTime::UNIX_EPOCH);
    (snap.clip_count, snap.total_bytes, snap.favourite_count)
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
    compute_storage_retention_snapshot(clips_dir, meta, max_gb, max_days, now).preview
}

/// Execute automatic storage retention cleanup on `clips_dir`, deleting oldest non-favourite
/// `.mp4` clips (and all matching `.bookmarks.toml` / `.wisp.json` / `.audio.json` sidecars) that
/// exceed `max_days` or `max_gb`. Clips starred as Favourites in `meta` are **never** deleted.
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
        let _ = prune_orphaned_sidecars(clips_dir);
        return report;
    }

    let mut actual_freed = 0_u64;
    let mut removed_filenames: Vec<&str> = Vec::with_capacity(to_delete.len());
    for idx in to_delete {
        let clip = &clips[idx];
        if fs::remove_file(&clip.path).is_ok() {
            remove_clip_sidecars(&clip.path);
            removed_filenames.push(&clip.filename);
            actual_freed += clip.size_bytes;
        }
    }
    report.freed_bytes = actual_freed;
    if !removed_filenames.is_empty() {
        meta.remove_clips(removed_filenames);
        let _ = meta.save(clips_dir);
    }
    let _ = prune_orphaned_sidecars(clips_dir);
    report
}

/// Summary of reorganizing a clips directory's legacy root metadata into `<clips_dir>/.wisp/`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClipsLayoutMigrationReport {
    /// True if root `.wisp-library.toml` (or `.replay-library.toml`) moved to `.wisp/library.toml`.
    pub migrated_library_meta: bool,
    /// Number of root `<stem>.bookmarks.toml` files moved into `.wisp/bookmarks/`.
    pub moved_bookmarks: usize,
    /// Number of root `<stem>.wisp.json` sidecars moved into `.wisp/sidecars/`.
    pub moved_sidecars: usize,
    /// Number of root `<stem>.mp4.audio.json` / `<stem>.audio.json` files moved into `.wisp/audio/`.
    pub moved_audio_manifests: usize,
    /// Number of byte-identical legacy root duplicates removed because canonical `.wisp/` already matched.
    pub removed_duplicate_legacy: usize,
    /// Number of orphaned sidecar files removed (matching `.mp4` / `.mp4.part` no longer exists).
    pub removed_orphan_sidecars: usize,
    /// Number of legacy files left untouched because a differing canonical file already existed.
    pub skipped_conflicts: usize,
    /// Number of individual files that failed to move or delete (e.g. locked by another process)
    /// while remaining files continued migrating.
    pub failed_ops: usize,
}

impl ClipsLayoutMigrationReport {
    /// Total number of metadata files moved or cleaned up.
    #[must_use]
    pub const fn total_changes(self) -> usize {
        (self.migrated_library_meta as usize)
            + self.moved_bookmarks
            + self.moved_sidecars
            + self.moved_audio_manifests
            + self.removed_duplicate_legacy
            + self.removed_orphan_sidecars
    }

    /// True if no files needed to be moved, deduplicated, pruned, or retried.
    #[must_use]
    pub const fn is_clean(self) -> bool {
        self.total_changes() == 0 && self.skipped_conflicts == 0 && self.failed_ops == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LegacySidecarKind {
    Bookmarks,
    OpenSidecar,
    AudioManifest { unambiguously_wisp: bool },
}

fn strip_suffix_ascii_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() <= suffix.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    if !s.is_char_boundary(split) {
        return None;
    }
    s[split..]
        .eq_ignore_ascii_case(suffix)
        .then_some(&s[..split])
}

struct SameFileScratch {
    buf_a: Vec<u8>,
    buf_b: Vec<u8>,
}

impl SameFileScratch {
    const fn new() -> Self {
        Self {
            buf_a: Vec::new(),
            buf_b: Vec::new(),
        }
    }

    fn buffers(&mut self) -> (&mut [u8], &mut [u8]) {
        if self.buf_a.is_empty() {
            self.buf_a.resize(SAME_FILE_CHUNK_BYTES, 0);
            self.buf_b.resize(SAME_FILE_CHUNK_BYTES, 0);
        }
        (&mut self.buf_a, &mut self.buf_b)
    }
}

fn read_chunk(file: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn same_file_bytes_with_scratch(a: &Path, b: &Path, scratch: &mut SameFileScratch) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    if ma.len() == 0 {
        return true;
    }
    let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else {
        return false;
    };
    let (buf_a, buf_b) = scratch.buffers();
    let mut first = true;
    loop {
        let to_read = if first {
            first = false;
            SAME_FILE_FIRST_PROBE_BYTES.min(buf_a.len())
        } else {
            buf_a.len()
        };
        let (Ok(na), Ok(nb)) = (
            read_chunk(&mut fa, &mut buf_a[..to_read]),
            read_chunk(&mut fb, &mut buf_b[..to_read]),
        ) else {
            return false;
        };
        if na != nb || buf_a[..na] != buf_b[..nb] {
            return false;
        }
        if na < to_read {
            return true;
        }
    }
}

struct PreparedWispDirs {
    wisp_dir: PathBuf,
    bookmarks_dir: PathBuf,
    sidecars_dir: PathBuf,
    audio_dir: PathBuf,
    wisp_ready: bool,
    bookmarks_ready: bool,
    sidecars_ready: bool,
    audio_ready: bool,
}

impl PreparedWispDirs {
    fn new(clips_dir: &Path) -> Self {
        let wisp_dir = wisp_metadata_dir(clips_dir);
        let bookmarks_dir = wisp_dir.join(BOOKMARKS_SUBDIR);
        let sidecars_dir = wisp_dir.join(wisp_ipc::SIDECARS_SUBDIR_NAME);
        let audio_dir = wisp_dir.join(AUDIO_MANIFESTS_SUBDIR);
        Self {
            wisp_dir,
            bookmarks_dir,
            sidecars_dir,
            audio_dir,
            wisp_ready: false,
            bookmarks_ready: false,
            sidecars_ready: false,
            audio_ready: false,
        }
    }

    fn ensure_wisp_dir(&mut self) -> io::Result<()> {
        if !self.wisp_ready {
            fs::create_dir_all(&self.wisp_dir)?;
            wisp_ipc::mark_directory_hidden_on_windows(&self.wisp_dir);
            self.wisp_ready = true;
        }
        Ok(())
    }

    fn ensure_subdir(&mut self, kind: LegacySidecarKind) -> io::Result<()> {
        self.ensure_wisp_dir()?;
        match kind {
            LegacySidecarKind::Bookmarks => {
                if !self.bookmarks_ready {
                    fs::create_dir_all(&self.bookmarks_dir)?;
                    self.bookmarks_ready = true;
                }
            }
            LegacySidecarKind::OpenSidecar => {
                if !self.sidecars_ready {
                    fs::create_dir_all(&self.sidecars_dir)?;
                    self.sidecars_ready = true;
                }
            }
            LegacySidecarKind::AudioManifest { .. } => {
                if !self.audio_ready {
                    fs::create_dir_all(&self.audio_dir)?;
                    self.audio_ready = true;
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirMtimeStamp {
    secs: u64,
    nanos: u32,
}

impl DirMtimeStamp {
    const fn is_coarse(self) -> bool {
        // Whole-second (e.g. FAT32/ext3/1s-granularity) or epoch-zero timestamps cannot reliably
        // distinguish same-second drops into `<clips_dir>`, so fall back to a full scan.
        self.secs == 0 || self.nanos == 0
    }
}

fn dir_mtime_stamp_from_meta(meta: &fs::Metadata) -> Option<DirMtimeStamp> {
    if !meta.is_dir() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let since_epoch = modified.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(DirMtimeStamp {
        secs: since_epoch.as_secs(),
        nanos: since_epoch.subsec_nanos(),
    })
}

fn clips_dir_mtime_stamp(clips_dir: &Path) -> Option<DirMtimeStamp> {
    let meta = fs::metadata(clips_dir).ok()?;
    dir_mtime_stamp_from_meta(&meta)
}

fn format_layout_marker(stamp: DirMtimeStamp) -> String {
    format!(
        "v1\ndir_mtime_secs={}\ndir_mtime_nanos={}\n",
        stamp.secs, stamp.nanos
    )
}

fn parse_layout_marker_mtime(raw: &str) -> Option<DirMtimeStamp> {
    let mut lines = raw.lines();
    if lines.next()?.trim() != "v1" {
        return None;
    }
    let mut secs: Option<u64> = None;
    let mut nanos: Option<u32> = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (key, value) = trimmed.split_once('=')?;
        match key {
            "dir_mtime_secs" => secs = value.parse::<u64>().ok(),
            "dir_mtime_nanos" => {
                let parsed = value.parse::<u32>().ok()?;
                if parsed >= 1_000_000_000 {
                    return None;
                }
                nanos = Some(parsed);
            }
            _ => return None,
        }
    }
    Some(DirMtimeStamp {
        secs: secs?,
        nanos: nanos?,
    })
}

fn layout_marker_is_fresh_for_meta(clips_dir: &Path, clips_dir_meta: &fs::Metadata) -> bool {
    let Some(current) = dir_mtime_stamp_from_meta(clips_dir_meta) else {
        return false;
    };
    if current.is_coarse() {
        return false;
    }
    let marker = wisp_layout_marker_path(clips_dir);
    let Ok(raw) = fs::read_to_string(marker) else {
        return false;
    };
    let Some(recorded) = parse_layout_marker_mtime(&raw) else {
        return false;
    };
    if recorded.is_coarse() {
        return false;
    }
    current == recorded
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveOutcome {
    Removed,
    AlreadyGone,
    Failed,
}

fn remove_file_benign_not_found(path: &Path) -> RemoveOutcome {
    match fs::remove_file(path) {
        Ok(()) => RemoveOutcome::Removed,
        Err(err) if err.kind() == io::ErrorKind::NotFound => RemoveOutcome::AlreadyGone,
        Err(_) => RemoveOutcome::Failed,
    }
}

#[cfg(windows)]
fn encode_wide_nul(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide = Vec::with_capacity(path.as_os_str().len() + 1);
    for unit in path.as_os_str().encode_wide() {
        if unit == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains interior NUL byte",
            ));
        }
        wide.push(unit);
    }
    wide.push(0);
    Ok(wide)
}

#[cfg(windows)]
fn move_file_no_overwrite_windows(src: &Path, dst: &Path) -> io::Result<()> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }

    let src_w = encode_wide_nul(src)?;
    let dst_w = encode_wide_nul(dst)?;
    // SAFETY: Both `src_w` and `dst_w` are valid NUL-terminated UTF-16 path buffers kept alive
    // for the duration of the Win32 call. Flags = `0` explicitly omits `MOVEFILE_REPLACE_EXISTING`
    // and `MOVEFILE_COPY_ALLOWED`, making same-volume moves kernel-atomic and non-overwriting
    // across NTFS, FAT32, exFAT, and ReFS (including `FILE_ATTRIBUTE_READONLY` files).
    let ok = unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) };
    if ok != 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(windows)]
fn is_cross_device_error(err: &io::Error) -> bool {
    const ERROR_NOT_SAME_DEVICE: i32 = 17;
    err.kind() == io::ErrorKind::CrossesDevices || err.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE)
}

fn write_bytes_create_new(dst: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let base = dst
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("wisp");
    let pid = std::process::id();
    let mut tmp_path = None;
    for _ in 0..8 {
        let seq = MIGRATION_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base}.{pid}.{seq}.migtmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(err) = file
                    .write_all(bytes)
                    .and_then(|()| file.flush())
                    .and_then(|()| file.sync_all())
                {
                    drop(file);
                    let _ = fs::remove_file(&candidate);
                    return Err(err);
                }
                drop(file);
                tmp_path = Some(candidate);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let Some(tmp) = tmp_path else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp file for atomic create-new write",
        ));
    };

    #[cfg(windows)]
    {
        // Same-directory atomic no-overwrite rename works on NTFS, FAT32, exFAT, and ReFS without
        // ever exposing a 0-byte or partially written file at `dst`.
        if let Err(err) = move_file_no_overwrite_windows(&tmp, dst) {
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let link_res = fs::hard_link(&tmp, dst);
        let _ = fs::remove_file(&tmp);
        match link_res {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(err),
            Err(_) => {
                // Target filesystem does not support hard links on Unix; fall back to
                // kernel-enforced `create_new(true)` so an existing `dst` is never overwritten.
            }
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)?;
        file.write_all(bytes).and_then(|()| file.flush())
    }
}

fn move_file_cross_volume_without_overwrite(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to overwrite existing {}", dst.display()),
        ));
    }
    let bytes = fs::read(src)?;
    write_bytes_create_new(dst, &bytes)?;
    match fs::remove_file(src) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            // Intentionally do NOT unlink `dst`: a concurrent live UI/daemon write may already
            // have updated `dst` after it was created, so blindly deleting `dst` could destroy
            // newer user edits. Returning `Err` keeps `.layout-v1` unwritten so the next migration
            // pass either cleans up the identical `src` duplicate or preserves newer edits in `dst`.
            Err(err)
        }
    }
}

#[cfg(windows)]
fn move_file_without_overwrite(src: &Path, dst: &Path) -> io::Result<()> {
    // Primary same-volume path: Win32 `MoveFileExW(src, dst, 0)` is a single kernel-atomic,
    // non-overwriting rename across NTFS, FAT32, exFAT, and ReFS. It moves read-only files cleanly
    // with zero two-link rollback window.
    match move_file_no_overwrite_windows(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_cross_device_error(&err) => {
            move_file_cross_volume_without_overwrite(src, dst)
        }
        Err(err) => Err(err),
    }
}

#[cfg(not(windows))]
fn move_file_without_overwrite(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::hard_link(src, dst) {
        Ok(()) => match fs::remove_file(src) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => {
                // Intentionally do NOT unlink `dst`: concurrent writers may have already updated
                // `dst` after the link was created.
                Err(err)
            }
        },
        Err(err)
            if err.kind() == io::ErrorKind::AlreadyExists
                || err.kind() == io::ErrorKind::NotFound =>
        {
            Err(err)
        }
        Err(_) => move_file_cross_volume_without_overwrite(src, dst),
    }
}

fn resolve_existing_legacy_duplicate_or_conflict(
    legacy_path: &Path,
    existing_canonical: &Path,
    dry_run: bool,
    scratch: &mut SameFileScratch,
    report: &mut ClipsLayoutMigrationReport,
    mutated_root: &mut bool,
) {
    if same_file_bytes_with_scratch(legacy_path, existing_canonical, scratch) {
        if dry_run {
            report.removed_duplicate_legacy += 1;
        } else {
            match remove_file_benign_not_found(legacy_path) {
                RemoveOutcome::Removed => {
                    *mutated_root = true;
                    report.removed_duplicate_legacy += 1;
                }
                RemoveOutcome::AlreadyGone => {}
                RemoveOutcome::Failed => {
                    report.failed_ops += 1;
                }
            }
        }
    } else if !legacy_path.exists() {
        // User or concurrent process already moved or deleted this legacy file.
    } else {
        report.skipped_conflicts += 1;
    }
}

fn collect_active_clip_stems(clips_dir: &Path) -> io::Result<HashSet<String>> {
    let mut active_stems = HashSet::new();
    for entry in fs::read_dir(clips_dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4") {
            active_stems.insert(stem.to_ascii_lowercase());
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4.part") {
            active_stems.insert(stem.to_ascii_lowercase());
        }
    }
    Ok(active_stems)
}

fn prune_orphaned_sidecars_in_subdirs(
    subdirs: &[(PathBuf, &str)],
    active_stems: &HashSet<String>,
    dry_run: bool,
) -> usize {
    let mut removed = 0_usize;
    for (subdir, suffix) in subdirs {
        let Ok(entries) = fs::read_dir(subdir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = strip_suffix_ascii_ci(&name, suffix) else {
                continue;
            };
            if !active_stems.contains(&stem.to_ascii_lowercase())
                && (dry_run || fs::remove_file(entry.path()).is_ok())
            {
                removed += 1;
            }
        }
    }
    removed
}

fn prune_orphaned_sidecars_in_wisp_dir(
    clips_dir: &Path,
    active_stems: &HashSet<String>,
    dry_run: bool,
) -> usize {
    let wisp_dir = wisp_metadata_dir(clips_dir);
    if !wisp_dir.is_dir() {
        return 0;
    }
    let subdirs = [
        (wisp_dir.join(BOOKMARKS_SUBDIR), ".bookmarks.toml"),
        (wisp_dir.join(wisp_ipc::SIDECARS_SUBDIR_NAME), ".wisp.json"),
        (wisp_dir.join(AUDIO_MANIFESTS_SUBDIR), ".audio.json"),
    ];
    prune_orphaned_sidecars_in_subdirs(&subdirs, active_stems, dry_run)
}

/// Remove orphaned sidecars inside `<clips_dir>/.wisp/{bookmarks,sidecars,audio}` whose matching
/// `.mp4` (or active `.mp4.part`) no longer exists.
pub fn prune_orphaned_sidecars(clips_dir: &Path) -> io::Result<usize> {
    if !clips_dir.is_dir() {
        return Ok(0);
    }
    let active_stems = collect_active_clip_stems(clips_dir)?;
    Ok(prune_orphaned_sidecars_in_wisp_dir(
        clips_dir,
        &active_stems,
        false,
    ))
}

fn clips_dir_has_pending_legacy_files(clips_dir: &Path) -> io::Result<bool> {
    let mut active_stems: HashSet<String> = HashSet::new();
    let mut generic_audio_stems: Vec<String> = Vec::new();

    for entry in fs::read_dir(clips_dir)? {
        let Ok(entry) = entry else {
            return Ok(true);
        };
        let Ok(ft) = entry.file_type() else {
            return Ok(true);
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4") {
            active_stems.insert(stem.to_ascii_lowercase());
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4.part") {
            active_stems.insert(stem.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case(LEGACY_WISP_LIBRARY_META_FILENAME)
            || name.eq_ignore_ascii_case(LEGACY_REPLAY_LIBRARY_META_FILENAME)
            || strip_suffix_ascii_ci(&name, ".bookmarks.toml").is_some()
            || strip_suffix_ascii_ci(&name, ".wisp.json").is_some()
            || strip_suffix_ascii_ci(&name, ".mp4.audio.json").is_some()
        {
            return Ok(true);
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".audio.json") {
            generic_audio_stems.push(stem.to_ascii_lowercase());
        }
    }

    Ok(generic_audio_stems
        .iter()
        .any(|stem| active_stems.contains(stem)))
}

fn organize_clips_directory(
    clips_dir: &Path,
    dry_run: bool,
) -> io::Result<ClipsLayoutMigrationReport> {
    organize_clips_directory_with_hook(clips_dir, dry_run, || {})
}

fn organize_clips_directory_with_hook(
    clips_dir: &Path,
    dry_run: bool,
    after_scan: impl FnOnce(),
) -> io::Result<ClipsLayoutMigrationReport> {
    let mut report = ClipsLayoutMigrationReport::default();
    if !clips_dir.is_dir() {
        return Ok(report);
    }
    let pre_mtime = clips_dir_mtime_stamp(clips_dir);
    let mut mutated_root = false;

    let mut active_stems: HashSet<String> = HashSet::new();
    let mut legacy_wisp_lib: Option<PathBuf> = None;
    let mut legacy_replay_lib: Option<PathBuf> = None;
    let mut legacy_sidecars: Vec<(PathBuf, String, LegacySidecarKind)> = Vec::new();

    for entry in fs::read_dir(clips_dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4") {
            active_stems.insert(stem.to_ascii_lowercase());
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4.part") {
            active_stems.insert(stem.to_ascii_lowercase());
        } else if name.eq_ignore_ascii_case(LEGACY_WISP_LIBRARY_META_FILENAME) {
            legacy_wisp_lib = Some(path);
        } else if name.eq_ignore_ascii_case(LEGACY_REPLAY_LIBRARY_META_FILENAME) {
            legacy_replay_lib = Some(path);
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".bookmarks.toml") {
            legacy_sidecars.push((path, stem.to_string(), LegacySidecarKind::Bookmarks));
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".wisp.json") {
            legacy_sidecars.push((path, stem.to_string(), LegacySidecarKind::OpenSidecar));
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".mp4.audio.json") {
            legacy_sidecars.push((
                path,
                stem.to_string(),
                LegacySidecarKind::AudioManifest {
                    unambiguously_wisp: true,
                },
            ));
        } else if let Some(stem) = strip_suffix_ascii_ci(&name, ".audio.json") {
            legacy_sidecars.push((
                path,
                stem.to_string(),
                LegacySidecarKind::AudioManifest {
                    unambiguously_wisp: false,
                },
            ));
        }
    }

    let mut prepared = PreparedWispDirs::new(clips_dir);
    let wisp_existed = prepared.wisp_dir.is_dir();
    let bookmarks_existed = wisp_existed && prepared.bookmarks_dir.is_dir();
    let sidecars_existed = wisp_existed && prepared.sidecars_dir.is_dir();
    let audio_existed = wisp_existed && prepared.audio_dir.is_dir();
    let mut scratch = SameFileScratch::new();

    // Ensure `.wisp/` carries the Windows hidden attribute whenever it already exists.
    if !dry_run && wisp_existed {
        wisp_ipc::mark_directory_hidden_on_windows(&prepared.wisp_dir);
        prepared.wisp_ready = true;
    }

    // 1. Migrate legacy root library metadata (`library.toml`).
    let canonical_lib = prepared.wisp_dir.join(LIBRARY_META_FILENAME);
    let mut canonical_lib_ref: Option<PathBuf> =
        (wisp_existed && canonical_lib.is_file()).then(|| canonical_lib.clone());

    // Test hook placed right after scanning the directory and snapshotting pre-existing `.wisp/`
    // state so tests can deterministically exercise concurrent mid-migration deletes and edits.
    after_scan();

    for legacy_path in [legacy_wisp_lib, legacy_replay_lib].into_iter().flatten() {
        if canonical_lib_ref.is_none() {
            if !dry_run {
                let created_wisp = !prepared.wisp_ready;
                match prepared.ensure_wisp_dir().and_then(|()| {
                    if created_wisp {
                        mutated_root = true;
                    }
                    move_file_without_overwrite(&legacy_path, &canonical_lib)
                }) {
                    Ok(()) => {
                        mutated_root = true;
                        canonical_lib_ref = Some(canonical_lib.clone());
                        report.migrated_library_meta = true;
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound && !legacy_path.exists() => {
                        // User or concurrent process deleted/moved this legacy file mid-migration.
                        if canonical_lib.is_file() {
                            canonical_lib_ref = Some(canonical_lib.clone());
                        }
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::AlreadyExists
                            || canonical_lib.is_file() =>
                    {
                        // Concurrent live UI/daemon write created `.wisp/library.toml`; never
                        // overwrite it. Resolve the legacy file as duplicate or conflict.
                        canonical_lib_ref = Some(canonical_lib.clone());
                        resolve_existing_legacy_duplicate_or_conflict(
                            &legacy_path,
                            &canonical_lib,
                            dry_run,
                            &mut scratch,
                            &mut report,
                            &mut mutated_root,
                        );
                    }
                    Err(_) => {
                        report.failed_ops += 1;
                    }
                }
            } else {
                canonical_lib_ref = Some(legacy_path);
                report.migrated_library_meta = true;
            }
        } else if let Some(ref existing) = canonical_lib_ref {
            resolve_existing_legacy_duplicate_or_conflict(
                &legacy_path,
                existing,
                dry_run,
                &mut scratch,
                &mut report,
                &mut mutated_root,
            );
        }
    }

    // 2. Migrate legacy root per-clip sidecars (and clean up orphaned Wisp sidecars).
    // Process unambiguous Wisp sidecars (including `.mp4.audio.json`) ahead of generic
    // `.audio.json` so canonical manifests always take priority.
    legacy_sidecars.sort_by(|a, b| {
        let rank = |k: LegacySidecarKind| match k {
            LegacySidecarKind::Bookmarks => 0_u8,
            LegacySidecarKind::OpenSidecar => 1_u8,
            LegacySidecarKind::AudioManifest {
                unambiguously_wisp: true,
            } => 2_u8,
            LegacySidecarKind::AudioManifest {
                unambiguously_wisp: false,
            } => 3_u8,
        };
        rank(a.2).cmp(&rank(b.2)).then_with(|| a.0.cmp(&b.0))
    });
    let mut planned_dsts: BTreeMap<(u8, String), PathBuf> = BTreeMap::new();
    for (src_path, stem, kind) in legacy_sidecars {
        let stem_lower = stem.to_ascii_lowercase();
        let has_clip = active_stems.contains(&stem_lower);
        if !has_clip {
            let prune = match kind {
                LegacySidecarKind::Bookmarks | LegacySidecarKind::OpenSidecar => true,
                LegacySidecarKind::AudioManifest { unambiguously_wisp } => unambiguously_wisp,
            };
            if prune {
                if dry_run {
                    report.removed_orphan_sidecars += 1;
                } else {
                    match remove_file_benign_not_found(&src_path) {
                        RemoveOutcome::Removed => {
                            mutated_root = true;
                            report.removed_orphan_sidecars += 1;
                        }
                        RemoveOutcome::AlreadyGone => {}
                        RemoveOutcome::Failed => {
                            report.failed_ops += 1;
                        }
                    }
                }
            }
            continue;
        }

        let (bucket, subdir_existed, dst_path) = match kind {
            LegacySidecarKind::Bookmarks => (
                0_u8,
                bookmarks_existed,
                prepared
                    .bookmarks_dir
                    .join(format!("{stem}.bookmarks.toml")),
            ),
            LegacySidecarKind::OpenSidecar => (
                1_u8,
                sidecars_existed,
                prepared.sidecars_dir.join(format!("{stem}.wisp.json")),
            ),
            LegacySidecarKind::AudioManifest { .. } => (
                2_u8,
                audio_existed,
                prepared.audio_dir.join(format!("{stem}.audio.json")),
            ),
        };
        let dst_key = (bucket, stem_lower);

        let existing_target = if subdir_existed && dst_path.is_file() {
            Some(dst_path.clone())
        } else {
            planned_dsts.get(&dst_key).cloned()
        };

        if existing_target.is_none() {
            let moved_ok = if !dry_run {
                let created_wisp = !prepared.wisp_ready;
                match prepared.ensure_subdir(kind).and_then(|()| {
                    if created_wisp {
                        mutated_root = true;
                    }
                    move_file_without_overwrite(&src_path, &dst_path)
                }) {
                    Ok(()) => {
                        mutated_root = true;
                        planned_dsts.insert(dst_key, dst_path);
                        true
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound && !src_path.exists() => {
                        // User or concurrent process deleted/moved this sidecar mid-migration.
                        if dst_path.is_file() {
                            planned_dsts.insert(dst_key, dst_path);
                        }
                        false
                    }
                    Err(err)
                        if err.kind() == io::ErrorKind::AlreadyExists || dst_path.is_file() =>
                    {
                        // Concurrent live UI/daemon write created the canonical `.wisp/` sidecar;
                        // never overwrite it. Resolve the legacy file as duplicate or conflict.
                        planned_dsts.insert(dst_key, dst_path.clone());
                        resolve_existing_legacy_duplicate_or_conflict(
                            &src_path,
                            &dst_path,
                            dry_run,
                            &mut scratch,
                            &mut report,
                            &mut mutated_root,
                        );
                        false
                    }
                    Err(_) => {
                        report.failed_ops += 1;
                        false
                    }
                }
            } else {
                planned_dsts.insert(dst_key, src_path);
                true
            };
            if moved_ok {
                match kind {
                    LegacySidecarKind::Bookmarks => report.moved_bookmarks += 1,
                    LegacySidecarKind::OpenSidecar => report.moved_sidecars += 1,
                    LegacySidecarKind::AudioManifest { .. } => report.moved_audio_manifests += 1,
                }
            }
        } else if let Some(ref existing) = existing_target {
            resolve_existing_legacy_duplicate_or_conflict(
                &src_path,
                existing,
                dry_run,
                &mut scratch,
                &mut report,
                &mut mutated_root,
            );
        }
    }

    // 3. Clean up any orphaned sidecars already inside pre-existing `.wisp/` subdirs whose `.mp4`
    // was deleted externally (freshly created subdirs only contain active clips moved in step 2).
    if wisp_existed {
        let mut subdirs_to_prune = Vec::with_capacity(3);
        if bookmarks_existed {
            subdirs_to_prune.push((prepared.bookmarks_dir.clone(), ".bookmarks.toml"));
        }
        if sidecars_existed {
            subdirs_to_prune.push((prepared.sidecars_dir.clone(), ".wisp.json"));
        }
        if audio_existed {
            subdirs_to_prune.push((prepared.audio_dir.clone(), ".audio.json"));
        }
        report.removed_orphan_sidecars +=
            prune_orphaned_sidecars_in_subdirs(&subdirs_to_prune, &active_stems, dry_run);
    }

    if !dry_run {
        let marker = wisp_layout_marker_path(clips_dir);
        if report.skipped_conflicts == 0 && report.failed_ops == 0 {
            let created_wisp = !prepared.wisp_ready;
            if prepared.ensure_wisp_dir().is_ok() {
                if created_wisp {
                    mutated_root = true;
                }
                let post_mtime = clips_dir_mtime_stamp(clips_dir);
                let marker_safe = match post_mtime {
                    Some(stamp) if !stamp.is_coarse() => {
                        if mutated_root {
                            // Verify no legacy root files were dropped into `<clips_dir>` after
                            // the initial `read_dir` whose mtime bump would otherwise be absorbed
                            // into `post_mtime`.
                            matches!(clips_dir_has_pending_legacy_files(clips_dir), Ok(false))
                                && clips_dir_mtime_stamp(clips_dir) == Some(stamp)
                        } else {
                            pre_mtime == Some(stamp)
                        }
                    }
                    _ => false,
                };
                if let (true, Some(stamp)) = (marker_safe, post_mtime) {
                    let already_current = fs::read_to_string(&marker)
                        .ok()
                        .and_then(|raw| parse_layout_marker_mtime(&raw))
                        == Some(stamp);
                    if !already_current {
                        let payload = format_layout_marker(stamp);
                        let _ = crate::write_bytes_atomic(&marker, "mkrtmp", payload.as_bytes());
                    }
                } else {
                    // Coarse/unavailable mtime, concurrent root change, or newly dropped legacy
                    // files detected: remove any stale marker so the next check safely rescans.
                    let _ = fs::remove_file(&marker);
                }
            }
        } else {
            let _ = fs::remove_file(&marker);
        }
    }

    Ok(report)
}

/// Preview what [`migrate_clips_directory`] would move or clean up without modifying any files.
pub fn preview_clips_directory_migration(
    clips_dir: &Path,
) -> io::Result<ClipsLayoutMigrationReport> {
    organize_clips_directory(clips_dir, true)
}

/// Fast startup migration entry point that skips full directory-wide scans when
/// `<clips_dir>/.wisp/.layout-v1` is present and matches `<clips_dir>`'s current modification
/// timestamp.
///
/// If legacy files are dropped into `<clips_dir>` later (bumping its directory `mtime` on NTFS),
/// or if the marker is missing, unparseable, or backed by a coarse-granularity timestamp, this
/// automatically falls back to a full migration scan.
///
/// Explicit user commands (`wisp.exe organize-clips`) should call [`migrate_clips_directory`]
/// instead so an unconditional scan always runs regardless of the marker.
pub fn organize_clips_directory_if_needed(
    clips_dir: &Path,
) -> io::Result<ClipsLayoutMigrationReport> {
    let Ok(meta) = fs::metadata(clips_dir) else {
        return Ok(ClipsLayoutMigrationReport::default());
    };
    if !meta.is_dir() || layout_marker_is_fresh_for_meta(clips_dir, &meta) {
        return Ok(ClipsLayoutMigrationReport::default());
    }
    organize_clips_directory(clips_dir, false)
}

/// Safely and idempotently reorganize legacy root Wisp metadata files inside `clips_dir` into the
/// hidden `<clips_dir>/.wisp/` directory (`library.toml`, `bookmarks/`, `sidecars/`, `audio/`),
/// never overwriting differing canonical files and removing orphaned sidecars whose `.mp4` no
/// longer exists.
pub fn migrate_clips_directory(clips_dir: &Path) -> io::Result<ClipsLayoutMigrationReport> {
    organize_clips_directory(clips_dir, false)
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
        assert!(
            library_meta_path(&dir).is_file(),
            "library metadata must persist under .wisp/library.toml"
        );
        assert!(
            !dir.join(LEGACY_WISP_LIBRARY_META_FILENAME).exists(),
            "root directory must not contain legacy .wisp-library.toml after save"
        );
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
    fn retention_deletes_oldest_non_favourites_and_all_sidecars_while_protecting_starred_clips() {
        let dir = temp_dir("retention");
        let fav_path = dir.join("01_old_fav.mp4");
        let old_path = dir.join("02_old_norm.mp4");
        let new_path = dir.join("03_new_norm.mp4");

        fs::write(&fav_path, vec![1_u8; 4096]).expect("write fav");
        crate::write_bytes_atomic(&bookmarks_sidecar_path(&fav_path), "tmp", b"bookmark = []")
            .expect("fav bm");
        crate::write_bytes_atomic(&crate::audio_manifest_sidecar_path(&fav_path), "tmp", b"{}")
            .expect("fav audio meta");
        crate::write_bytes_atomic(&wisp_ipc::clip_sidecar_path(&fav_path), "tmp", b"{}")
            .expect("fav open sidecar");
        std::thread::sleep(Duration::from_millis(20));

        fs::write(&old_path, vec![2_u8; 4096]).expect("write old");
        crate::write_bytes_atomic(&bookmarks_sidecar_path(&old_path), "tmp", b"bookmark = []")
            .expect("old bm");
        crate::write_bytes_atomic(&crate::audio_manifest_sidecar_path(&old_path), "tmp", b"{}")
            .expect("old audio meta");
        crate::write_bytes_atomic(&wisp_ipc::clip_sidecar_path(&old_path), "tmp", b"{}")
            .expect("old open sidecar");
        // Also seed a legacy root sidecar to verify unified cleanup removes both generations.
        fs::write(legacy_bookmarks_sidecar_path(&old_path), "bookmark = []").expect("legacy bm");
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
            bookmarks_sidecar_path(&fav_path).exists(),
            "favourited clip bookmarks sidecar MUST survive retention"
        );
        assert!(
            crate::audio_manifest_sidecar_path(&fav_path).exists(),
            "favourited clip audio manifest sidecar MUST survive retention"
        );
        assert!(
            wisp_ipc::clip_sidecar_path(&fav_path).exists(),
            "favourited clip open .wisp.json sidecar MUST survive retention"
        );
        assert!(!old_path.exists(), "old non-favourite must be removed");
        assert!(!bookmarks_sidecar_path(&old_path).exists());
        assert!(!legacy_bookmarks_sidecar_path(&old_path).exists());
        assert!(!crate::audio_manifest_sidecar_path(&old_path).exists());
        assert!(!wisp_ipc::clip_sidecar_path(&old_path).exists());
        assert!(!new_path.exists());
        assert!(!meta.clip_in_folder(&fid, "02_old_norm.mp4"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_clips_directory_organizes_legacy_files_prunes_orphans_and_preserves_conflicts() {
        let dir = temp_dir("migrate_layout");

        // Active clip with all 3 legacy root sidecars.
        let clip_a = dir.join("wisp_20261229_clip_a.mp4");
        fs::write(&clip_a, b"mp4-a").expect("clip a");
        fs::write(
            dir.join("wisp_20261229_clip_a.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 1.5\nlabel = \"KILL\"\n",
        )
        .expect("bm a");
        fs::write(
            dir.join("wisp_20261229_clip_a.wisp.json"),
            r#"{"clip_id":"wisp_20261229_clip_a"}"#,
        )
        .expect("wisp json a");
        fs::write(
            dir.join("wisp_20261229_clip_a.mp4.audio.json"),
            r#"{"categories":{}}"#,
        )
        .expect("audio json a");

        // Active in-progress continuous recording (.mp4.part) must protect its sidecar.
        let active_part = dir.join("wisp_live_rec.mp4.part");
        fs::write(&active_part, b"partial").expect("part");
        fs::write(
            dir.join("wisp_live_rec.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 4.0\nlabel = \"LIVE\"\n",
        )
        .expect("part bm");

        // Legacy library metadata at root.
        let legacy_lib_text = "favourites = [\"wisp_20261229_clip_a.mp4\"]\nfolders = []\n";
        fs::write(dir.join(LEGACY_WISP_LIBRARY_META_FILENAME), legacy_lib_text)
            .expect("legacy lib");

        // Orphan Wisp sidecars (matching .mp4 no longer exists).
        fs::write(dir.join("deleted_clip.bookmarks.toml"), "bookmark = []").expect("orphan bm");
        fs::write(dir.join("deleted_clip.wisp.json"), "{}").expect("orphan wisp.json");
        fs::write(dir.join("deleted_clip.mp4.audio.json"), "{}").expect("orphan audio.json");

        // Unrelated user files must NEVER be moved or deleted.
        let user_notes = dir.join("my_notes.json");
        let user_toml = dir.join("custom.toml");
        let user_audio_json = dir.join("unrelated.audio.json");
        fs::write(&user_notes, r#"{"hello":"world"}"#).expect("user json");
        fs::write(&user_toml, "key = 1\n").expect("user toml");
        fs::write(&user_audio_json, "{}").expect("user audio json");

        // Dry-run preview must report exact counts without mutating disk.
        let preview = preview_clips_directory_migration(&dir).expect("preview");
        assert!(preview.migrated_library_meta);
        assert_eq!(preview.moved_bookmarks, 2);
        assert_eq!(preview.moved_sidecars, 1);
        assert_eq!(preview.moved_audio_manifests, 1);
        assert_eq!(preview.removed_orphan_sidecars, 3);
        assert_eq!(preview.skipped_conflicts, 0);
        assert!(
            dir.join(LEGACY_WISP_LIBRARY_META_FILENAME).is_file(),
            "dry-run must not modify files"
        );
        assert!(!wisp_metadata_dir(&dir).exists());

        // Real migration moves active metadata into `.wisp/` and prunes orphans.
        let report = migrate_clips_directory(&dir).expect("migrate");
        assert_eq!(report, preview);
        assert!(library_meta_path(&dir).is_file());
        assert!(!dir.join(LEGACY_WISP_LIBRARY_META_FILENAME).exists());
        assert!(bookmarks_sidecar_path(&clip_a).is_file());
        assert!(wisp_ipc::clip_sidecar_path(&clip_a).is_file());
        assert!(crate::audio_manifest_sidecar_path(&clip_a).is_file());
        assert!(bookmarks_sidecar_path(&dir.join("wisp_live_rec.mp4")).is_file());
        assert!(!dir.join("deleted_clip.bookmarks.toml").exists());
        assert!(!dir.join("deleted_clip.wisp.json").exists());
        assert!(!dir.join("deleted_clip.mp4.audio.json").exists());

        // Unrelated user files untouched.
        assert!(user_notes.is_file());
        assert!(user_toml.is_file());
        assert!(user_audio_json.is_file());

        // Library metadata remains readable with identical favourites.
        let loaded = LibraryMetadata::try_load(&dir).expect("load migrated library");
        assert!(loaded.is_favourite("wisp_20261229_clip_a.mp4"));

        // Second run is a clean no-op.
        let second = migrate_clips_directory(&dir).expect("second migrate");
        assert!(second.is_clean(), "second migration pass must be clean");

        // Conflict safety: differing legacy copy is preserved, identical legacy duplicate is removed.
        fs::write(
            dir.join("wisp_20261229_clip_a.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 99.0\nlabel = \"DIFFERENT\"\n",
        )
        .expect("conflicting legacy bm");
        fs::write(
            dir.join("wisp_20261229_clip_a.wisp.json"),
            r#"{"clip_id":"wisp_20261229_clip_a"}"#,
        )
        .expect("identical legacy wisp json");
        // Conflicting legacy library metadata must also survive subsequent saves to `.wisp/library.toml`.
        fs::write(
            dir.join(LEGACY_WISP_LIBRARY_META_FILENAME),
            "favourites = [\"spared_conflict.mp4\"]\nfolders = []\n",
        )
        .expect("conflicting legacy lib");
        let conflict_report = migrate_clips_directory(&dir).expect("conflict migrate");
        assert_eq!(conflict_report.skipped_conflicts, 2);
        assert_eq!(conflict_report.removed_duplicate_legacy, 1);
        assert!(dir.join("wisp_20261229_clip_a.bookmarks.toml").is_file());
        assert!(!dir.join("wisp_20261229_clip_a.wisp.json").exists());
        assert!(dir.join(LEGACY_WISP_LIBRARY_META_FILENAME).is_file());
        loaded
            .save(&dir)
            .expect("save canonical library without clobbering spared legacy conflict");
        assert!(
            dir.join(LEGACY_WISP_LIBRARY_META_FILENAME).is_file(),
            "saving canonical library must preserve spared conflicting legacy root file"
        );

        // When both `.mp4.audio.json` and generic `.audio.json` exist for a clip, `.mp4.audio.json`
        // takes precedence and dry-run matches real migration.
        let clip_b = dir.join("clip_b.mp4");
        fs::write(&clip_b, b"mp4-b").expect("clip b");
        fs::write(
            dir.join("clip_b.mp4.audio.json"),
            r#"{"source":"mp4_audio"}"#,
        )
        .expect("mp4 audio");
        fs::write(
            dir.join("clip_b.audio.json"),
            r#"{"source":"generic_audio"}"#,
        )
        .expect("generic audio");
        let both_preview = preview_clips_directory_migration(&dir).expect("preview both audio");
        assert_eq!(both_preview.moved_audio_manifests, 1);
        let both_report = migrate_clips_directory(&dir).expect("migrate both audio");
        assert_eq!(both_report.moved_audio_manifests, 1);
        assert_eq!(
            fs::read_to_string(crate::audio_manifest_sidecar_path(&clip_b)).expect("read dst"),
            r#"{"source":"mp4_audio"}"#
        );
        assert!(
            dir.join("clip_b.audio.json").is_file(),
            "differing generic .audio.json must be preserved as conflict"
        );

        // Removing the clip externally causes `.wisp/` orphan pruning on the next pass.
        fs::remove_file(&clip_a).expect("remove clip a");
        let prune_report = migrate_clips_directory(&dir).expect("prune after external delete");
        assert!(prune_report.removed_orphan_sidecars >= 3);
        assert!(!bookmarks_sidecar_path(&clip_a).exists());
        assert!(!wisp_ipc::clip_sidecar_path(&clip_a).exists());
        assert!(!crate::audio_manifest_sidecar_path(&clip_a).exists());

        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
            let attrs = fs::metadata(wisp_metadata_dir(&dir))
                .expect("wisp dir metadata")
                .file_attributes();
            assert_ne!(
                attrs & FILE_ATTRIBUTE_HIDDEN,
                0,
                ".wisp directory must have FILE_ATTRIBUTE_HIDDEN on Windows"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_derived_path_with_ext_checks_target_extension_collisions() {
        let dir = temp_dir("derived_ext");
        let clip = dir.join("match_01.mp4");
        fs::write(&clip, b"mp4").expect("write clip");

        let first_wav = unique_derived_path_with_ext(&clip, "remix", "_", "wav");
        assert_eq!(first_wav, dir.join("match_01_remix.wav"));

        // Creating match_01_remix.wav (without any match_01_remix.mp4) must advance to _2.wav.
        fs::write(&first_wav, b"wav").expect("write first wav");
        let second_wav = unique_derived_path_with_ext(&clip, "remix", "_", ".wav");
        assert_eq!(second_wav, dir.join("match_01_remix_2.wav"));

        // MP4 derivation remains unaffected because match_01_remix.mp4 does not exist.
        assert_eq!(
            unique_derived_clip_path(&clip, "remix", "_"),
            dir.join("match_01_remix.mp4")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn ensure_dir_mtime_changed(dir: &Path, previous: Option<DirMtimeStamp>) {
        // On NTFS directory mtime ticks at ~0.5 ms; creating multiple files usually advances it
        // immediately. If all writes landed in the exact same tick, touch & remove a probe file
        // until the OS clock tick advances (bounded, zero fixed sleeps).
        let probe = dir.join(".mtime_tick_probe");
        let start = std::time::Instant::now();
        while clips_dir_mtime_stamp(dir) == previous && start.elapsed() < Duration::from_secs(1) {
            let _ = fs::write(&probe, b"");
            let _ = fs::remove_file(&probe);
            std::thread::yield_now();
        }
    }

    #[test]
    fn library_metadata_index_stays_synced_across_deser_mutations_and_bulk_remove() {
        let raw_toml = r#"
favourites = ["Clip_Alpha.mp4", "clip_beta.mp4"]

[[folders]]
id = "clutches"
name = "Clutches"
clips = ["Clip_Alpha.mp4", "clip_gamma.mp4"]

[[folders]]
id = "funny"
name = "Funny"
clips = ["clip_delta.mp4"]

[clips."Clip_Alpha.mp4"]
game = "Valorant"
tags = ["ACE"]

[clips."clip_gamma.mp4"]
game = "CS2"
"#;
        let mut meta: LibraryMetadata = toml::from_str(raw_toml).expect("deser library metadata");
        // Deserialization must auto-populate case-insensitive O(1) lookup indices.
        assert!(meta.is_favourite("clip_alpha.mp4"));
        assert!(meta.is_favourite("CLIP_ALPHA.MP4"));
        assert!(meta.is_favourite("clip_beta.mp4"));
        assert!(!meta.is_favourite("clip_gamma.mp4"));
        assert_eq!(meta.folder_id_for_clip("clip_alpha.mp4"), Some("clutches"));
        assert!(meta.clip_in_folder("clutches", "CLIP_GAMMA.MP4"));
        assert_eq!(
            meta.clip_meta("clip_alpha.mp4")
                .and_then(|m| m.game.as_deref()),
            Some("Valorant")
        );
        assert_eq!(
            meta.clip_meta("Clip_Alpha.mp4")
                .and_then(|m| m.game.as_deref()),
            Some("Valorant")
        );

        // Add & move mutations keep indices synced.
        assert!(meta.toggle_favourite("clip_gamma.mp4"));
        assert!(meta.is_favourite("CLIP_GAMMA.MP4"));
        meta.set_clip_folder("clip_alpha.mp4", Some("funny"));
        assert_eq!(meta.folder_id_for_clip("Clip_Alpha.mp4"), Some("funny"));
        assert!(!meta.clip_in_folder("clutches", "Clip_Alpha.mp4"));
        assert!(meta.clip_in_folder("funny", "clip_alpha.mp4"));

        // Calibration updates existing canonical key case-insensitively without duplicating keys.
        meta.set_clip_vrf_calibration("CLIP_ALPHA.MP4", Some("match-1".into()), Some(120), Some(3));
        assert_eq!(meta.clips.len(), 2);
        assert_eq!(
            meta.clip_meta("clip_alpha.mp4")
                .and_then(|m| m.vrf_offset_ms),
            Some(120)
        );

        // Single remove_clip clears favourite, folder, and clip meta indices.
        meta.remove_clip("CLIP_ALPHA.MP4");
        assert!(!meta.is_favourite("Clip_Alpha.mp4"));
        assert_eq!(meta.folder_id_for_clip("Clip_Alpha.mp4"), None);
        assert!(meta.clip_meta("Clip_Alpha.mp4").is_none());

        // Batched remove_clips clears multiple clips in one pass.
        meta.remove_clips(["CLIP_BETA.MP4", "clip_gamma.mp4", "missing.mp4"]);
        assert!(!meta.is_favourite("clip_beta.mp4"));
        assert!(!meta.is_favourite("clip_gamma.mp4"));
        assert_eq!(meta.folder_id_for_clip("clip_gamma.mp4"), None);
        assert!(meta.clip_meta("clip_gamma.mp4").is_none());
        assert_eq!(meta.folder_id_for_clip("clip_delta.mp4"), Some("funny"));

        // Deleting a folder removes its clips from the folder index.
        assert!(meta.delete_folder("funny"));
        assert_eq!(meta.folder_id_for_clip("clip_delta.mp4"), None);

        // Serialized TOML schema remains unchanged (no index fields leaked).
        let serialized = toml::to_string_pretty(&meta).expect("serialize");
        assert!(!serialized.contains("index"));
        assert!(!serialized.contains("favourites_lower"));
    }

    #[test]
    fn storage_retention_snapshot_matches_usage_and_preview_parity() {
        let dir = temp_dir("snapshot_parity");
        let fav = dir.join("01_Fav_Clip.mp4");
        let old = dir.join("02_old.mp4");
        let recent = dir.join("03_recent.mp4");
        let non_mp4 = dir.join("notes.txt");

        fs::write(&fav, vec![1_u8; 3000]).expect("write fav");
        std::thread::sleep(Duration::from_millis(15));
        fs::write(&old, vec![2_u8; 5000]).expect("write old");
        std::thread::sleep(Duration::from_millis(15));
        fs::write(&recent, vec![3_u8; 7000]).expect("write recent");
        fs::write(&non_mp4, b"ignore me").expect("write txt");

        let mut meta = LibraryMetadata::default();
        meta.toggle_favourite("01_fav_clip.mp4");

        let future_now = SystemTime::now() + Duration::from_secs(45 * 86_400);
        for &(max_gb, max_days) in &[(0, 0), (0, 30), (1, 0), (1, 30)] {
            let snap =
                compute_storage_retention_snapshot(&dir, &meta, max_gb, max_days, future_now);
            let usage = compute_clips_folder_usage(&dir, &meta);
            let preview = preview_storage_retention(&dir, &meta, max_gb, max_days, future_now);
            assert_eq!(
                (snap.clip_count, snap.total_bytes, snap.favourite_count),
                usage
            );
            assert_eq!(snap.preview, preview);
            assert_eq!(snap.clip_count, 3);
            assert_eq!(snap.total_bytes, 15_000);
            assert_eq!(snap.favourite_count, 1);
        }

        let snap_age = compute_storage_retention_snapshot(&dir, &meta, 0, 30, future_now);
        assert_eq!(snap_age.preview.deleted_by_age, 2);
        assert_eq!(snap_age.preview.freed_bytes, 12_000);
        assert_eq!(snap_age.preview.remaining_bytes, 3_000);
    }

    #[test]
    fn layout_marker_fast_path_skips_when_unchanged_and_auto_migrates_dropped_legacy_files() {
        let dir = temp_dir("layout_marker_fast_path");
        let clip_a = dir.join("clip_a.mp4");
        fs::write(&clip_a, b"mp4-a").expect("clip a");
        fs::write(
            dir.join("clip_a.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 2.0\nlabel = \"KILL\"\n",
        )
        .expect("bm a");
        fs::write(
            dir.join(LEGACY_WISP_LIBRARY_META_FILENAME),
            "favourites = [\"clip_a.mp4\"]\nfolders = []\n",
        )
        .expect("legacy lib");

        // Dry-run preview must never create `.wisp/` or the layout marker.
        let preview = preview_clips_directory_migration(&dir).expect("preview");
        assert_eq!(preview.moved_bookmarks, 1);
        assert!(preview.migrated_library_meta);
        assert!(!wisp_layout_marker_path(&dir).exists());

        // First startup migration moves legacy files and writes `.wisp/.layout-v1` with root mtime.
        let first = organize_clips_directory_if_needed(&dir).expect("first startup migrate");
        assert_eq!(first.moved_bookmarks, 1);
        assert!(first.migrated_library_meta);
        let marker = wisp_layout_marker_path(&dir);
        assert!(
            marker.is_file(),
            "clean migration must write .wisp/.layout-v1 marker"
        );
        let first_stamp = clips_dir_mtime_stamp(&dir);
        let recorded_stamp =
            parse_layout_marker_mtime(&fs::read_to_string(&marker).expect("read marker"));
        assert_eq!(recorded_stamp, first_stamp);

        // Prove the O(1) fast path skips scanning when `<clips_dir>` is unchanged: adding a
        // synthetic orphan inside `.wisp/bookmarks/` does not bump `<clips_dir>` root mtime.
        let synthetic_orphan = wisp_metadata_dir(&dir)
            .join(BOOKMARKS_SUBDIR)
            .join("synthetic_orphan.bookmarks.toml");
        fs::write(&synthetic_orphan, "bookmark = []").expect("write synthetic orphan");
        let skipped = organize_clips_directory_if_needed(&dir).expect("fast-path skip");
        assert!(skipped.is_clean());
        assert!(
            synthetic_orphan.is_file(),
            "fast-path startup check must skip full scan when root dir mtime matches marker"
        );

        // Explicit CLI `organize-clips` (`migrate_clips_directory`) still scans unconditionally.
        let explicit = migrate_clips_directory(&dir).expect("explicit CLI migrate");
        assert_eq!(explicit.removed_orphan_sidecars, 1);
        assert!(!synthetic_orphan.exists());

        // Drop new legacy sidecars into the already-migrated folder (bumping `<clips_dir>` mtime).
        let stamp_before_drop = clips_dir_mtime_stamp(&dir);
        let clip_b = dir.join("clip_b.mp4");
        fs::write(&clip_b, b"mp4-b").expect("clip b");
        let legacy_bm_b = dir.join("clip_b.bookmarks.toml");
        let legacy_sc_b = dir.join("clip_b.wisp.json");
        let legacy_au_b = dir.join("clip_b.mp4.audio.json");
        fs::write(
            &legacy_bm_b,
            "[[bookmark]]\noffset_secs = 5.0\nlabel = \"ACE\"\n",
        )
        .expect("bm b");
        fs::write(&legacy_sc_b, r#"{"clip_id":"clip_b"}"#).expect("sc b");
        fs::write(&legacy_au_b, r#"{"categories":{}}"#).expect("audio b");
        ensure_dir_mtime_changed(&dir, stamp_before_drop);

        // Startup fast-path MUST detect the changed root mtime and auto-migrate the dropped files.
        let auto_migrated =
            organize_clips_directory_if_needed(&dir).expect("auto-detect dropped legacy files");
        assert_eq!(auto_migrated.moved_bookmarks, 1);
        assert_eq!(auto_migrated.moved_sidecars, 1);
        assert_eq!(auto_migrated.moved_audio_manifests, 1);
        assert_eq!(auto_migrated.failed_ops, 0);
        assert!(!legacy_bm_b.exists());
        assert!(!legacy_sc_b.exists());
        assert!(!legacy_au_b.exists());
        assert!(bookmarks_sidecar_path(&clip_b).is_file());
        assert!(wisp_ipc::clip_sidecar_path(&clip_b).is_file());
        assert!(crate::audio_manifest_sidecar_path(&clip_b).is_file());
        assert_eq!(
            parse_layout_marker_mtime(&fs::read_to_string(&marker).expect("read updated marker")),
            clips_dir_mtime_stamp(&dir),
            "marker must update to the new post-migration root dir mtime"
        );

        // Unparseable, legacy `"1\n"`, coarse (`nanos=0`), and missing markers must all fall back
        // to scanning cleanly and rewrite a valid marker.
        for bad_marker in [
            Some("1\n"),
            Some("not-a-valid-marker"),
            Some("v1\ndir_mtime_secs=1700000000\ndir_mtime_nanos=0\n"),
            None,
        ] {
            match bad_marker {
                Some(contents) => fs::write(&marker, contents).expect("write bad marker"),
                None => {
                    let _ = fs::remove_file(&marker);
                }
            }
            fs::write(&synthetic_orphan, "bookmark = []").expect("seed fallback check orphan");
            let fallback = organize_clips_directory_if_needed(&dir).expect("fallback scan");
            assert_eq!(
                fallback.removed_orphan_sidecars, 1,
                "invalid/coarse/missing marker ({bad_marker:?}) must trigger fallback scan"
            );
            assert!(!synthetic_orphan.exists());
            assert_eq!(
                parse_layout_marker_mtime(&fs::read_to_string(&marker).expect("read repaired")),
                clips_dir_mtime_stamp(&dir)
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_mid_migration_not_found_deletions_are_handled_benignly() {
        let dir = temp_dir("concurrent_not_found");
        let wisp_bookmarks = wisp_metadata_dir(&dir).join(BOOKMARKS_SUBDIR);
        fs::create_dir_all(&wisp_bookmarks).expect("create wisp bookmarks");

        // Surviving clip + legacy sidecar that must still migrate cleanly.
        let clip_keep = dir.join("keep.mp4");
        fs::write(&clip_keep, b"mp4-keep").expect("keep mp4");
        fs::write(
            dir.join("keep.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 1.0\nlabel = \"KEEP\"\n",
        )
        .expect("keep bm");

        // Active clip + sidecars that the user deletes mid-migration.
        let clip_gone = dir.join("gone.mp4");
        let gone_bm = dir.join("gone.bookmarks.toml");
        let gone_sc = dir.join("gone.wisp.json");
        fs::write(&clip_gone, b"mp4-gone").expect("gone mp4");
        fs::write(
            &gone_bm,
            "[[bookmark]]\noffset_secs = 2.0\nlabel = \"GONE\"\n",
        )
        .expect("gone bm");
        fs::write(&gone_sc, r#"{"clip_id":"gone"}"#).expect("gone sc");

        // Duplicate legacy sidecar + orphan legacy sidecar + legacy library meta deleted mid-flight.
        let clip_dup = dir.join("dup.mp4");
        let dup_legacy_bm = dir.join("dup.bookmarks.toml");
        let dup_content = "[[bookmark]]\noffset_secs = 3.0\nlabel = \"DUP\"\n";
        fs::write(&clip_dup, b"mp4-dup").expect("dup mp4");
        fs::write(wisp_bookmarks.join("dup.bookmarks.toml"), dup_content).expect("dup canon");
        fs::write(&dup_legacy_bm, dup_content).expect("dup legacy");

        let orphan_gone = dir.join("orphan_gone.bookmarks.toml");
        fs::write(&orphan_gone, "bookmark = []").expect("orphan gone");

        let legacy_lib = dir.join(LEGACY_WISP_LIBRARY_META_FILENAME);
        fs::write(&legacy_lib, "favourites = [\"gone.mp4\"]\nfolders = []\n").expect("legacy lib");

        let report = organize_clips_directory_with_hook(&dir, false, || {
            // Simulate concurrent user/UI deletion after `read_dir` discovered these files.
            fs::remove_file(&clip_gone).expect("delete gone mp4");
            fs::remove_file(&gone_bm).expect("delete gone bm");
            fs::remove_file(&gone_sc).expect("delete gone sc");
            fs::remove_file(&dup_legacy_bm).expect("delete dup legacy");
            fs::remove_file(&orphan_gone).expect("delete orphan");
            fs::remove_file(&legacy_lib).expect("delete legacy lib");
        })
        .expect("mid-migration deletions must not error");

        assert_eq!(
            report.failed_ops, 0,
            "ErrorKind::NotFound on deleted legacy sources must be benign, not failed_ops"
        );
        assert_eq!(report.skipped_conflicts, 0);
        assert_eq!(report.moved_bookmarks, 1);
        assert!(bookmarks_sidecar_path(&clip_keep).is_file());
        assert!(!bookmarks_sidecar_path(&clip_gone).exists());
        assert!(!wisp_ipc::clip_sidecar_path(&clip_gone).exists());
        assert!(wisp_bookmarks.join("dup.bookmarks.toml").is_file());

        // Direct helper check: missing source returns NotFound and leaves destination untouched.
        let missing_err = move_file_without_overwrite(
            &dir.join("does_not_exist.bookmarks.toml"),
            &wisp_bookmarks.join("does_not_exist.bookmarks.toml"),
        )
        .expect_err("missing src must return NotFound");
        assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);
        assert!(
            !wisp_bookmarks
                .join("does_not_exist.bookmarks.toml")
                .exists()
        );
        assert_eq!(
            remove_file_benign_not_found(&dir.join("already_deleted.toml")),
            RemoveOutcome::AlreadyGone
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_live_ui_wisp_edits_are_never_overwritten_during_migration() {
        let dir = temp_dir("concurrent_no_overwrite");
        let clip_a = dir.join("clip_a.mp4");
        fs::write(&clip_a, b"mp4-a").expect("clip a");

        // Legacy root files present when background migration starts (no `.wisp/` yet).
        let legacy_lib = dir.join(LEGACY_WISP_LIBRARY_META_FILENAME);
        let legacy_bm = dir.join("clip_a.bookmarks.toml");
        let legacy_sc = dir.join("clip_a.wisp.json");
        let legacy_au = dir.join("clip_a.mp4.audio.json");
        fs::write(&legacy_lib, "favourites = []\nfolders = []\n").expect("legacy lib");
        fs::write(
            &legacy_bm,
            "[[bookmark]]\noffset_secs = 1.0\nlabel = \"OLD\"\n",
        )
        .expect("legacy bm");
        fs::write(&legacy_sc, r#"{"clip_id":"clip_a","ver":"old"}"#).expect("legacy sc");
        fs::write(&legacy_au, r#"{"source":"old_legacy"}"#).expect("legacy au");

        let newer_lib = "favourites = [\"clip_a.mp4\"]\nfolders = []\n";
        let newer_bm = "[[bookmark]]\noffset_secs = 9.5\nlabel = \"LIVE_UI_EDIT\"\n";
        let newer_sc = r#"{"clip_id":"clip_a","ver":"newer_live_ui"}"#;
        let newer_au = r#"{"source":"newer_live_ui"}"#;

        let report = organize_clips_directory_with_hook(&dir, false, || {
            // Simulate live UI writing newer canonical `.wisp/` files mid-migration, after the
            // initial `read_dir` and `.wisp/` existence snapshot saw none of them.
            crate::write_bytes_atomic(&library_meta_path(&dir), "tmp", newer_lib.as_bytes())
                .expect("live UI library.toml");
            crate::write_bytes_atomic(&bookmarks_sidecar_path(&clip_a), "tmp", newer_bm.as_bytes())
                .expect("live UI bookmarks");
            crate::write_bytes_atomic(
                &wisp_ipc::clip_sidecar_path(&clip_a),
                "tmp",
                newer_sc.as_bytes(),
            )
            .expect("live UI sidecar");
            crate::write_bytes_atomic(
                &crate::audio_manifest_sidecar_path(&clip_a),
                "tmp",
                newer_au.as_bytes(),
            )
            .expect("live UI audio manifest");
        })
        .expect("migration must succeed without overwriting live UI edits");

        assert_eq!(report.failed_ops, 0);
        assert_eq!(report.skipped_conflicts, 4);
        assert!(!report.migrated_library_meta);
        assert_eq!(report.moved_bookmarks, 0);
        assert_eq!(report.moved_sidecars, 0);
        assert_eq!(report.moved_audio_manifests, 0);

        // Every newer `.wisp/` file MUST retain its exact live UI content.
        assert_eq!(
            fs::read_to_string(library_meta_path(&dir)).expect("read newer lib"),
            newer_lib
        );
        assert_eq!(
            fs::read_to_string(bookmarks_sidecar_path(&clip_a)).expect("read newer bm"),
            newer_bm
        );
        assert_eq!(
            fs::read_to_string(wisp_ipc::clip_sidecar_path(&clip_a)).expect("read newer sc"),
            newer_sc
        );
        assert_eq!(
            fs::read_to_string(crate::audio_manifest_sidecar_path(&clip_a)).expect("read newer au"),
            newer_au
        );
        // Differing legacy copies are spared rather than silently deleted, and marker stays absent.
        assert!(legacy_lib.is_file());
        assert!(legacy_bm.is_file());
        assert!(legacy_sc.is_file());
        assert!(legacy_au.is_file());
        assert!(!wisp_layout_marker_path(&dir).exists());

        // Direct non-overwrite contract check on `move_file_without_overwrite`.
        let err = move_file_without_overwrite(&legacy_bm, &bookmarks_sidecar_path(&clip_a))
            .expect_err("must refuse to overwrite existing canonical file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read_to_string(bookmarks_sidecar_path(&clip_a)).expect("read after refusal"),
            newer_bm
        );

        // Sub-case: simulate `LibraryMetadata::save` concurrently creating `.wisp/library.toml`
        // AND removing legacy `.wisp-library.toml` mid-migration (benign, zero conflicts/failures).
        let dir2 = temp_dir("concurrent_lib_save");
        fs::write(
            dir2.join(LEGACY_WISP_LIBRARY_META_FILENAME),
            "favourites = []\nfolders = []\n",
        )
        .expect("legacy lib 2");
        let mut live_meta = LibraryMetadata::default();
        live_meta.toggle_favourite("starred_live.mp4");
        let report2 = organize_clips_directory_with_hook(&dir2, false, || {
            live_meta
                .save(&dir2)
                .expect("concurrent LibraryMetadata::save");
        })
        .expect("concurrent LibraryMetadata::save must complete cleanly");
        assert_eq!(report2.failed_ops, 0);
        assert_eq!(report2.skipped_conflicts, 0);
        let reloaded = LibraryMetadata::try_load(&dir2).expect("reload live meta");
        assert!(reloaded.is_favourite("starred_live.mp4"));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn same_size_different_content_conflict_is_preserved_across_chunk_boundaries() {
        let dir = temp_dir("stream_cmp_conflicts");
        let wisp_sidecars = wisp_metadata_dir(&dir).join(wisp_ipc::SIDECARS_SUBDIR_NAME);
        fs::create_dir_all(&wisp_sidecars).expect("create sidecars dir");

        // Span past both the 4 KiB initial probe and the 64 KiB streaming chunk boundary.
        let len = 128 * 1024 + 37;
        let canonical = vec![b'A'; len];

        // 1. Same-size differing early (inside 4 KiB probe).
        let mut diff_early = canonical.clone();
        diff_early[16] = b'Z';
        fs::write(dir.join("early.mp4"), b"mp4").expect("early mp4");
        fs::write(wisp_sidecars.join("early.wisp.json"), &canonical).expect("early canon");
        fs::write(dir.join("early.wisp.json"), &diff_early).expect("early legacy");

        // 2. Same-size differing ONLY on the very last byte (past 4 KiB + 64 KiB chunks).
        let mut diff_tail = canonical.clone();
        diff_tail[len - 1] = b'Q';
        fs::write(dir.join("tail.mp4"), b"mp4").expect("tail mp4");
        fs::write(wisp_sidecars.join("tail.wisp.json"), &canonical).expect("tail canon");
        fs::write(dir.join("tail.wisp.json"), &diff_tail).expect("tail legacy");

        // 3. Same-size identical multi-chunk sidecar.
        fs::write(dir.join("same.mp4"), b"mp4").expect("same mp4");
        fs::write(wisp_sidecars.join("same.wisp.json"), &canonical).expect("same canon");
        fs::write(dir.join("same.wisp.json"), &canonical).expect("same legacy");

        // 4. Zero-byte identical sidecar.
        fs::write(dir.join("empty.mp4"), b"mp4").expect("empty mp4");
        fs::write(wisp_sidecars.join("empty.wisp.json"), b"").expect("empty canon");
        fs::write(dir.join("empty.wisp.json"), b"").expect("empty legacy");

        let report = migrate_clips_directory(&dir).expect("migrate conflicts");
        assert_eq!(
            report.skipped_conflicts, 2,
            "both early-diff and tail-diff same-size files MUST be preserved as conflicts"
        );
        assert_eq!(report.removed_duplicate_legacy, 2);
        assert_eq!(report.failed_ops, 0);
        assert!(dir.join("early.wisp.json").is_file());
        assert!(dir.join("tail.wisp.json").is_file());
        assert!(!dir.join("same.wisp.json").exists());
        assert!(!dir.join("empty.wisp.json").exists());
        assert!(
            !wisp_layout_marker_path(&dir).exists(),
            "unresolved conflicts must prevent writing .wisp/.layout-v1"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn locked_or_conflicting_files_prevent_layout_marker_until_resolved() {
        let dir = temp_dir("locked_and_retry");
        let clip_ok = dir.join("ok.mp4");
        let clip_conflict = dir.join("conflict.mp4");
        fs::write(&clip_ok, b"mp4").expect("ok mp4");
        fs::write(dir.join("ok.wisp.json"), r#"{"clip_id":"ok"}"#).expect("ok legacy");
        fs::write(&clip_conflict, b"mp4").expect("conflict mp4");
        let wisp_sidecars = wisp_metadata_dir(&dir).join(wisp_ipc::SIDECARS_SUBDIR_NAME);
        fs::create_dir_all(&wisp_sidecars).expect("create sidecars dir");
        fs::write(
            wisp_sidecars.join("conflict.wisp.json"),
            r#"{"clip_id":"canonical"}"#,
        )
        .expect("conflict canon");
        let conflict_legacy = dir.join("conflict.wisp.json");
        fs::write(&conflict_legacy, r#"{"clip_id":"legacy_diff"}"#).expect("conflict legacy");

        #[cfg(windows)]
        let (locked_legacy, locked_handle) = {
            use std::os::windows::fs::OpenOptionsExt;
            let clip_locked = dir.join("locked.mp4");
            fs::write(&clip_locked, b"mp4").expect("locked mp4");
            let locked_path = dir.join("locked.wisp.json");
            fs::write(&locked_path, r#"{"clip_id":"locked"}"#).expect("locked legacy");
            let handle = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&locked_path)
                .expect("open exclusive lock");
            (locked_path, handle)
        };

        let first =
            organize_clips_directory_if_needed(&dir).expect("first pass with lock/conflict");
        assert_eq!(
            first.moved_sidecars, 1,
            "unblocked sidecars must still migrate"
        );
        assert_eq!(first.skipped_conflicts, 1);
        #[cfg(windows)]
        assert_eq!(
            first.failed_ops, 1,
            "exclusively locked file must record failed_ops"
        );
        assert!(
            !wisp_layout_marker_path(&dir).exists(),
            "layout marker must NOT be written while conflicts or failed_ops remain"
        );

        // Resolve conflict and release exclusive lock.
        fs::remove_file(&conflict_legacy).expect("resolve conflict");
        #[cfg(windows)]
        drop(locked_handle);

        // Because `.layout-v1` was not written, startup check retries cleanly and finishes.
        let retry = organize_clips_directory_if_needed(&dir).expect("retry after unlock");
        assert_eq!(retry.skipped_conflicts, 0);
        assert_eq!(retry.failed_ops, 0);
        #[cfg(windows)]
        {
            assert_eq!(retry.moved_sidecars, 1);
            assert!(!locked_legacy.exists());
            assert!(wisp_ipc::clip_sidecar_path(&dir.join("locked.mp4")).is_file());
        }
        assert!(
            wisp_layout_marker_path(&dir).is_file(),
            "layout marker must be written once retry finishes with zero conflicts/failures"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn clear_readonly(path: &Path) {
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[cfg(windows)]
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    perms.set_mode(perms.mode() | 0o200);
                }
                let _ = fs::set_permissions(path, perms);
            }
        }
    }

    #[test]
    fn readonly_legacy_files_migrate_cleanly_without_hardlink_leak() {
        let dir = temp_dir("readonly_legacy_migrate");
        let clip = dir.join("clip_ro.mp4");
        fs::write(&clip, b"mp4-ro").expect("clip ro");

        let legacy_lib = dir.join(LEGACY_WISP_LIBRARY_META_FILENAME);
        let legacy_bm = dir.join("clip_ro.bookmarks.toml");
        let legacy_sc = dir.join("clip_ro.wisp.json");
        let legacy_au = dir.join("clip_ro.mp4.audio.json");

        let lib_bytes = "favourites = [\"clip_ro.mp4\"]\nfolders = []\n";
        let bm_bytes = "[[bookmark]]\noffset_secs = 3.5\nlabel = \"RO_CLUTCH\"\n";
        let sc_bytes = r#"{"clip_id":"clip_ro"}"#;
        let au_bytes = r#"{"categories":{}}"#;

        fs::write(&legacy_lib, lib_bytes).expect("write legacy lib");
        fs::write(&legacy_bm, bm_bytes).expect("write legacy bm");
        fs::write(&legacy_sc, sc_bytes).expect("write legacy sc");
        fs::write(&legacy_au, au_bytes).expect("write legacy au");

        for path in [&legacy_lib, &legacy_bm, &legacy_sc, &legacy_au] {
            let mut perms = fs::metadata(path).expect("meta").permissions();
            perms.set_readonly(true);
            fs::set_permissions(path, perms).expect("set readonly");
        }

        let report =
            organize_clips_directory_if_needed(&dir).expect("readonly migration must succeed");
        assert!(report.migrated_library_meta);
        assert_eq!(report.moved_bookmarks, 1);
        assert_eq!(report.moved_sidecars, 1);
        assert_eq!(report.moved_audio_manifests, 1);
        assert_eq!(report.failed_ops, 0);
        assert_eq!(report.skipped_conflicts, 0);

        // Zero leaked read-only source files or duplicates at root.
        assert!(!legacy_lib.exists(), "legacy library.toml must be moved");
        assert!(!legacy_bm.exists(), "legacy bookmarks must be moved");
        assert!(!legacy_sc.exists(), "legacy sidecar must be moved");
        assert!(!legacy_au.exists(), "legacy audio manifest must be moved");

        // Canonical destinations exist with exact original contents.
        let dst_lib = library_meta_path(&dir);
        let dst_bm = bookmarks_sidecar_path(&clip);
        let dst_sc = wisp_ipc::clip_sidecar_path(&clip);
        let dst_au = crate::audio_manifest_sidecar_path(&clip);
        assert_eq!(fs::read_to_string(&dst_lib).expect("read lib"), lib_bytes);
        assert_eq!(fs::read_to_string(&dst_bm).expect("read bm"), bm_bytes);
        assert_eq!(fs::read_to_string(&dst_sc).expect("read sc"), sc_bytes);
        assert_eq!(fs::read_to_string(&dst_au).expect("read au"), au_bytes);

        // Layout marker must be written after clean read-only migration.
        assert!(
            wisp_layout_marker_path(&dir).is_file(),
            ".wisp/.layout-v1 must be written once read-only legacy files migrate cleanly"
        );
        let second = organize_clips_directory_if_needed(&dir).expect("second pass");
        assert!(second.is_clean());

        for path in [&dst_lib, &dst_bm, &dst_sc, &dst_au] {
            clear_readonly(path);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_file_without_overwrite_refuses_existing_dst_and_avoids_rollback_data_loss() {
        let dir = temp_dir("move_no_overwrite");

        // 1. Existing destination must never be overwritten.
        let src = dir.join("src.toml");
        let dst = dir.join("dst.toml");
        fs::write(&src, b"source-old").expect("write src");
        fs::write(&dst, b"dest-canonical-live-edit").expect("write dst");

        let err = move_file_without_overwrite(&src, &dst)
            .expect_err("must refuse to overwrite existing dst");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&dst).expect("read dst"),
            b"dest-canonical-live-edit"
        );
        assert_eq!(fs::read(&src).expect("read src"), b"source-old");

        // 2. Clean move succeeds when dst is absent (including read-only source).
        let ro_src = dir.join("ro_src.toml");
        let ro_dst = dir.join("ro_dst.toml");
        fs::write(&ro_src, b"readonly-payload").expect("write ro_src");
        let mut perms = fs::metadata(&ro_src).expect("ro meta").permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_src, perms).expect("set ro_src readonly");

        move_file_without_overwrite(&ro_src, &ro_dst).expect("move read-only file");
        assert!(!ro_src.exists());
        assert_eq!(fs::read(&ro_dst).expect("read ro_dst"), b"readonly-payload");
        clear_readonly(&ro_dst);

        // 3. Cross-volume fallback: refuses existing dst AND never blindly unlinks newly created
        // `dst` if removing `src` fails (e.g. read-only / locked source on Windows).
        let xvol_existing_err = move_file_cross_volume_without_overwrite(&src, &dst)
            .expect_err("cross-volume fallback must refuse existing dst");
        assert_eq!(xvol_existing_err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&dst).expect("read dst after xvol refusal"),
            b"dest-canonical-live-edit"
        );

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 0x0000_0001;

            let locked_src = dir.join("locked_xvol_src.toml");
            let locked_dst = dir.join("locked_xvol_dst.toml");
            fs::write(&locked_src, b"xvol-payload").expect("write locked_src");
            // Open with `FILE_SHARE_READ` only (no `FILE_SHARE_DELETE`): `fs::read` succeeds,
            // `write_bytes_create_new` publishes `locked_dst`, and `fs::remove_file` fails.
            let reader_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&locked_src)
                .expect("open shared read lock");

            let xvol_err = move_file_cross_volume_without_overwrite(&locked_src, &locked_dst)
                .expect_err("remove_file on non-share-delete source must return Err");
            assert_ne!(xvol_err.kind(), io::ErrorKind::AlreadyExists);
            assert!(
                locked_dst.is_file(),
                "cross-volume fallback MUST NOT blindly unlink dst on remove_file(src) failure"
            );
            assert_eq!(
                fs::read(&locked_dst).expect("read locked_dst"),
                b"xvol-payload"
            );
            assert!(locked_src.is_file());
            drop(reader_lock);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_bytes_create_new_is_atomic_and_refuses_existing_dst() {
        let dir = temp_dir("write_create_new_atomic");
        let target = dir.join("canonical.toml");
        let initial = b"favourites = [\"clip_1.mp4\"]\n";

        write_bytes_create_new(&target, initial).expect("initial create_new write");
        assert_eq!(fs::read(&target).expect("read initial"), initial);

        let err = write_bytes_create_new(&target, b"clobber-attempt")
            .expect_err("write_bytes_create_new must refuse existing dst");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&target).expect("read after refusal"),
            initial,
            "existing destination must remain completely untouched"
        );

        // No temporary `.migtmp` files may leak on either success or AlreadyExists refusal.
        let leftover_temps: Vec<_> = fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".migtmp"))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "no .migtmp files should remain after write_bytes_create_new: {leftover_temps:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mutating_migration_skips_layout_marker_when_legacy_file_dropped_mid_flight() {
        let dir = temp_dir("mutating_toctou_drop");
        let clip_a = dir.join("clip_a.mp4");
        fs::write(&clip_a, b"mp4-a").expect("clip a");
        fs::write(
            dir.join("clip_a.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 1.0\nlabel = \"A\"\n",
        )
        .expect("bm a");
        // Unrelated generic `.audio.json` without a matching `.mp4` must NOT block `.layout-v1`.
        let unrelated_audio = dir.join("unrelated.audio.json");
        fs::write(&unrelated_audio, "{}").expect("unrelated audio");

        // Pre-seed a stale layout marker to verify it is removed when a mid-flight drop is detected.
        let wisp_dir = wisp_metadata_dir(&dir);
        fs::create_dir_all(&wisp_dir).expect("create wisp dir");
        fs::write(
            wisp_layout_marker_path(&dir),
            "v1\ndir_mtime_secs=1\ndir_mtime_nanos=1\n",
        )
        .expect("seed stale marker");

        let clip_b = dir.join("clip_b.mp4");
        let legacy_bm_b = dir.join("clip_b.bookmarks.toml");
        let clip_c = dir.join("clip_c.mp4");
        let legacy_au_c = dir.join("clip_c.audio.json");

        let first = organize_clips_directory_with_hook(&dir, false, || {
            // Simulate legacy files dropped into `<clips_dir>` after the initial `read_dir` while
            // a mutating migration is in progress (their mtime bump gets absorbed into post_mtime).
            fs::write(&clip_b, b"mp4-b").expect("drop clip b");
            fs::write(
                &legacy_bm_b,
                "[[bookmark]]\noffset_secs = 2.0\nlabel = \"B\"\n",
            )
            .expect("drop bm b");
            fs::write(&clip_c, b"mp4-c").expect("drop clip c");
            fs::write(&legacy_au_c, r#"{"categories":{}}"#).expect("drop generic audio c");
        })
        .expect("mutating migration with concurrent drop");

        assert_eq!(first.moved_bookmarks, 1);
        assert_eq!(first.failed_ops, 0);
        assert_eq!(first.skipped_conflicts, 0);
        assert!(bookmarks_sidecar_path(&clip_a).is_file());
        assert!(
            !wisp_layout_marker_path(&dir).exists(),
            "layout marker MUST NOT be written when legacy files were dropped mid-migration"
        );

        // Next startup check must NOT skip: it migrates the mid-flight dropped legacy files and
        // writes `.layout-v1` once zero migratable legacy files remain (ignoring unrelated files).
        let second = organize_clips_directory_if_needed(&dir)
            .expect("follow-up pass must pick up mid-flight dropped legacy files");
        assert_eq!(second.moved_bookmarks, 1);
        assert_eq!(second.moved_audio_manifests, 1);
        assert_eq!(second.failed_ops, 0);
        assert_eq!(second.skipped_conflicts, 0);
        assert!(!legacy_bm_b.exists());
        assert!(!legacy_au_c.exists());
        assert!(bookmarks_sidecar_path(&clip_b).is_file());
        assert!(crate::audio_manifest_sidecar_path(&clip_c).is_file());
        assert!(unrelated_audio.is_file());
        assert!(
            wisp_layout_marker_path(&dir).is_file(),
            "layout marker must be written once all legacy files are migrated"
        );

        let third = organize_clips_directory_if_needed(&dir).expect("fast-path skip");
        assert!(third.is_clean());

        let _ = fs::remove_dir_all(&dir);
    }
}
