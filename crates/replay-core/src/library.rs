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
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Hidden metadata directory stored inside the configured clips directory.
pub const WISP_METADATA_DIR: &str = wisp_ipc::WISP_METADATA_DIR_NAME;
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

fn same_file_bytes(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b)) else {
        return false;
    };
    if ma.len() != mb.len() {
        return false;
    }
    match (fs::read(a), fs::read(b)) {
        (Ok(ba), Ok(bb)) => ba == bb,
        _ => false,
    }
}

fn move_file_preserving_dst(src: &Path, dst: &Path) -> io::Result<()> {
    if dst.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to overwrite existing {}", dst.display()),
        ));
    }
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
        wisp_ipc::hide_wisp_ancestor_dir(parent);
    }
    let mut last_rename_err = None;
    for attempt in 0..3 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if dst.exists() {
                    return Err(err);
                }
                let retryable = cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied;
                last_rename_err = Some(err);
                if retryable && attempt < 2 {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
                break;
            }
        }
    }
    let _ = last_rename_err;
    // Fallback for junctions / cross-volume `.wisp` mounts: atomic write to `dst`, then remove `src`.
    let bytes = fs::read(src)?;
    crate::write_bytes_atomic(dst, "migtmp", &bytes)?;
    let _ = fs::remove_file(src);
    Ok(())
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
    let mut removed = 0_usize;
    for (subdir, suffix) in subdirs {
        let Ok(entries) = fs::read_dir(&subdir) else {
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

fn organize_clips_directory(
    clips_dir: &Path,
    dry_run: bool,
) -> io::Result<ClipsLayoutMigrationReport> {
    let mut report = ClipsLayoutMigrationReport::default();
    if !clips_dir.is_dir() {
        return Ok(report);
    }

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

    // Ensure `.wisp/` carries the Windows hidden attribute whenever it already exists.
    let wisp_dir = wisp_metadata_dir(clips_dir);
    if !dry_run && wisp_dir.is_dir() {
        wisp_ipc::mark_directory_hidden_on_windows(&wisp_dir);
    }

    // 1. Migrate legacy root library metadata (`library.toml`).
    let canonical_lib = library_meta_path(clips_dir);
    let mut canonical_lib_ref: Option<PathBuf> =
        canonical_lib.is_file().then(|| canonical_lib.clone());
    for legacy_path in [legacy_wisp_lib, legacy_replay_lib].into_iter().flatten() {
        if canonical_lib_ref.is_none() {
            if !dry_run {
                match move_file_preserving_dst(&legacy_path, &canonical_lib) {
                    Ok(()) => {
                        canonical_lib_ref = Some(canonical_lib.clone());
                        report.migrated_library_meta = true;
                    }
                    Err(_) => {
                        report.failed_ops += 1;
                    }
                }
            } else {
                canonical_lib_ref = Some(legacy_path);
                report.migrated_library_meta = true;
            }
        } else if let Some(ref existing) = canonical_lib_ref
            && same_file_bytes(&legacy_path, existing)
        {
            if dry_run || fs::remove_file(&legacy_path).is_ok() {
                report.removed_duplicate_legacy += 1;
            } else {
                report.failed_ops += 1;
            }
        } else {
            report.skipped_conflicts += 1;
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
                if dry_run || fs::remove_file(&src_path).is_ok() {
                    report.removed_orphan_sidecars += 1;
                } else {
                    report.failed_ops += 1;
                }
            }
            continue;
        }

        let (bucket, dst_path) = match kind {
            LegacySidecarKind::Bookmarks => (
                0_u8,
                wisp_dir
                    .join(BOOKMARKS_SUBDIR)
                    .join(format!("{stem}.bookmarks.toml")),
            ),
            LegacySidecarKind::OpenSidecar => (
                1_u8,
                wisp_dir
                    .join(wisp_ipc::SIDECARS_SUBDIR_NAME)
                    .join(format!("{stem}.wisp.json")),
            ),
            LegacySidecarKind::AudioManifest { .. } => (
                2_u8,
                wisp_dir
                    .join(AUDIO_MANIFESTS_SUBDIR)
                    .join(format!("{stem}.audio.json")),
            ),
        };
        let dst_key = (bucket, stem_lower);

        let existing_target = if dst_path.is_file() {
            Some(dst_path.clone())
        } else {
            planned_dsts.get(&dst_key).cloned()
        };

        if existing_target.is_none() {
            let moved_ok = if !dry_run {
                match move_file_preserving_dst(&src_path, &dst_path) {
                    Ok(()) => {
                        planned_dsts.insert(dst_key, dst_path);
                        true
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
        } else if let Some(ref existing) = existing_target
            && same_file_bytes(&src_path, existing)
        {
            if dry_run || fs::remove_file(&src_path).is_ok() {
                report.removed_duplicate_legacy += 1;
            } else {
                report.failed_ops += 1;
            }
        } else {
            report.skipped_conflicts += 1;
        }
    }

    // 3. Clean up any orphaned sidecars already inside `.wisp/` whose `.mp4` was deleted externally.
    report.removed_orphan_sidecars +=
        prune_orphaned_sidecars_in_wisp_dir(clips_dir, &active_stems, dry_run);

    Ok(report)
}

/// Preview what [`migrate_clips_directory`] would move or clean up without modifying any files.
pub fn preview_clips_directory_migration(
    clips_dir: &Path,
) -> io::Result<ClipsLayoutMigrationReport> {
    organize_clips_directory(clips_dir, true)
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

        let _ = fs::remove_dir_all(&dir);
    }
}
