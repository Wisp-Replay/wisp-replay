//! Compile-time encapsulated state wrappers and O(1) structural fingerprints for cached UI views.
//!
//! Keeping the backing fields private inside this child module prevents `ControlApp` and `views/*`
//! from mutating `clips`, `library_meta`, or `ActiveClipPreview::bookmarks` without bumping the
//! paired revision counter. Each wrapper also provides an O(1) zero-allocation structural
//! fingerprint checked alongside the revision counter as defense-in-depth against stale caches.

use std::ops::Deref;
use std::path::Path;
use std::time::SystemTime;

use replay_core::{ClipBookmark, ClipEventMeta, CustomFolder, LibraryMetadata};

use crate::ClipEntry;

/// Zero-allocation deterministic FNV-1a 64-bit hasher for O(1) cache-key fingerprints.
#[derive(Clone, Copy)]
struct FastHasher(u64);

impl FastHasher {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    const fn new() -> Self {
        Self(Self::OFFSET)
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
        // Domain separator between variable-length fields.
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(Self::PRIME);
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.write_bytes(&v.to_le_bytes());
    }

    #[inline]
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn write_path(&mut self, p: &Path) {
        self.write_bytes(p.as_os_str().as_encoded_bytes());
    }

    #[inline]
    fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.write_u64(1);
                self.write_str(v);
            }
            None => self.write_u64(0),
        }
    }

    #[inline]
    fn write_system_time(&mut self, t: SystemTime) {
        match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => {
                self.write_u64(1);
                self.write_u64(d.as_secs());
                self.write_u64(u64::from(d.subsec_nanos()));
            }
            Err(err) => {
                let d = err.duration();
                self.write_u64(2);
                self.write_u64(d.as_secs());
                self.write_u64(u64::from(d.subsec_nanos()));
            }
        }
    }

    #[inline]
    const fn finish(self) -> u64 {
        self.0
    }
}

#[inline]
fn hash_bookmark(h: &mut FastHasher, bm: &ClipBookmark) {
    h.write_u64(bm.offset_secs.to_bits());
    h.write_str(&bm.label);
    h.write_str(&bm.created_label);
}

#[inline]
fn hash_clip_entry(h: &mut FastHasher, clip: &ClipEntry) {
    h.write_path(&clip.path);
    h.write_str(&clip.name);
    h.write_u64(clip.size_mb.to_bits());
    h.write_system_time(clip.modified);
    h.write_usize(clip.bookmarks.len());
    if let Some(first) = clip.bookmarks.first() {
        hash_bookmark(h, first);
    }
    if clip.bookmarks.len() > 1
        && let Some(last) = clip.bookmarks.last()
    {
        hash_bookmark(h, last);
    }
}

#[inline]
fn hash_folder(h: &mut FastHasher, folder: &CustomFolder) {
    h.write_str(&folder.id);
    h.write_str(&folder.name);
    h.write_usize(folder.clips.len());
    if let Some(first) = folder.clips.first() {
        h.write_str(first);
    }
    if folder.clips.len() > 1
        && let Some(last) = folder.clips.last()
    {
        h.write_str(last);
    }
}

#[inline]
fn hash_clip_event_meta(h: &mut FastHasher, key: &str, meta: &ClipEventMeta) {
    h.write_str(key);
    h.write_opt_str(meta.game_exe.as_deref());
    h.write_opt_str(meta.game.as_deref());
    h.write_opt_str(meta.game_mode.as_deref());
    h.write_opt_str(meta.map_name.as_deref());
    h.write_opt_str(meta.match_id.as_deref());
    h.write_u64(u64::from(meta.round.unwrap_or(0)));
    h.write_usize(meta.tags.len());
    if let Some(first) = meta.tags.first() {
        h.write_str(first);
    }
    if meta.tags.len() > 1
        && let Some(last) = meta.tags.last()
    {
        h.write_str(last);
    }
}

/// O(1) structural guard for `TrackedClips`: count + first/mid/last clip identity, size, mtime, and bookmarks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ClipsFingerprint {
    pub(crate) len: usize,
    pub(crate) sample_hash: u64,
}

pub(crate) fn clips_fingerprint(clips: &[ClipEntry]) -> ClipsFingerprint {
    let len = clips.len();
    let mut h = FastHasher::new();
    h.write_usize(len);
    if let Some(first) = clips.first() {
        hash_clip_entry(&mut h, first);
    }
    if len > 2 {
        hash_clip_entry(&mut h, &clips[len / 2]);
    }
    if len > 1
        && let Some(last) = clips.last()
    {
        hash_clip_entry(&mut h, last);
    }
    ClipsFingerprint {
        len,
        sample_hash: h.finish(),
    }
}

/// Encapsulated clip list whose mutations unconditionally increment its monotonic revision counter.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrackedClips {
    items: Vec<ClipEntry>,
    rev: u64,
}

impl TrackedClips {
    pub(crate) fn new(items: Vec<ClipEntry>) -> Self {
        Self { items, rev: 0 }
    }

    pub(crate) fn as_slice(&self) -> &[ClipEntry] {
        &self.items
    }

    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn fingerprint(&self) -> ClipsFingerprint {
        clips_fingerprint(&self.items)
    }

    pub(crate) fn replace(&mut self, items: Vec<ClipEntry>) {
        self.items = items;
        self.rev = self.rev.wrapping_add(1);
    }

    pub(crate) fn mutate<R>(&mut self, f: impl FnOnce(&mut Vec<ClipEntry>) -> R) -> R {
        let out = f(&mut self.items);
        self.rev = self.rev.wrapping_add(1);
        out
    }
}

impl Deref for TrackedClips {
    type Target = [ClipEntry];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl<'a> IntoIterator for &'a TrackedClips {
    type Item = &'a ClipEntry;
    type IntoIter = std::slice::Iter<'a, ClipEntry>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

/// O(1) structural guard for `TrackedLibraryMeta`: counts + first/last favourites, folders, and clip metadata entries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LibraryMetaFingerprint {
    pub(crate) favourites_len: usize,
    pub(crate) folders_len: usize,
    pub(crate) clips_len: usize,
    pub(crate) sample_hash: u64,
}

pub(crate) fn library_meta_fingerprint(meta: &LibraryMetadata) -> LibraryMetaFingerprint {
    let favourites_len = meta.favourites.len();
    let folders_len = meta.folders.len();
    let clips_len = meta.clips.len();

    let mut h = FastHasher::new();
    h.write_usize(favourites_len);
    if let Some(first) = meta.favourites.first() {
        h.write_str(first);
    }
    if favourites_len > 1
        && let Some(last) = meta.favourites.last()
    {
        h.write_str(last);
    }

    h.write_usize(folders_len);
    if let Some(first) = meta.folders.first() {
        hash_folder(&mut h, first);
    }
    if folders_len > 1
        && let Some(last) = meta.folders.last()
    {
        hash_folder(&mut h, last);
    }

    h.write_usize(clips_len);
    if let Some((k, v)) = meta.clips.first_key_value() {
        hash_clip_event_meta(&mut h, k, v);
    }
    if clips_len > 1
        && let Some((k, v)) = meta.clips.last_key_value()
    {
        hash_clip_event_meta(&mut h, k, v);
    }

    LibraryMetaFingerprint {
        favourites_len,
        folders_len,
        clips_len,
        sample_hash: h.finish(),
    }
}

/// Encapsulated `LibraryMetadata` whose mutations unconditionally increment its monotonic revision counter.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrackedLibraryMeta {
    inner: LibraryMetadata,
    rev: u64,
}

impl TrackedLibraryMeta {
    pub(crate) fn new(inner: LibraryMetadata) -> Self {
        Self { inner, rev: 0 }
    }

    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn fingerprint(&self) -> LibraryMetaFingerprint {
        library_meta_fingerprint(&self.inner)
    }

    pub(crate) fn replace(&mut self, inner: LibraryMetadata) {
        self.inner = inner;
        self.rev = self.rev.wrapping_add(1);
    }

    pub(crate) fn mutate<R>(&mut self, f: impl FnOnce(&mut LibraryMetadata) -> R) -> R {
        let out = f(&mut self.inner);
        self.rev = self.rev.wrapping_add(1);
        out
    }
}

impl Deref for TrackedLibraryMeta {
    type Target = LibraryMetadata;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// O(1) structural guard for timeline bookmarks: count + first/mid/last bookmark timestamp & label.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BookmarksFingerprint {
    pub(crate) len: usize,
    pub(crate) sample_hash: u64,
}

pub(crate) fn bookmarks_fingerprint(bookmarks: &[ClipBookmark]) -> BookmarksFingerprint {
    let len = bookmarks.len();
    let mut h = FastHasher::new();
    h.write_usize(len);
    if let Some(first) = bookmarks.first() {
        hash_bookmark(&mut h, first);
    }
    if len > 2 {
        hash_bookmark(&mut h, &bookmarks[len / 2]);
    }
    if len > 1
        && let Some(last) = bookmarks.last()
    {
        hash_bookmark(&mut h, last);
    }
    BookmarksFingerprint {
        len,
        sample_hash: h.finish(),
    }
}

/// Encapsulated clip bookmark list whose mutations unconditionally increment its monotonic revision counter.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrackedBookmarks {
    items: Vec<ClipBookmark>,
    rev: u64,
}

impl TrackedBookmarks {
    pub(crate) fn new(items: Vec<ClipBookmark>) -> Self {
        Self { items, rev: 0 }
    }

    pub(crate) fn as_slice(&self) -> &[ClipBookmark] {
        &self.items
    }

    pub(crate) fn rev(&self) -> u64 {
        self.rev
    }

    pub(crate) fn replace(&mut self, items: Vec<ClipBookmark>) {
        self.items = items;
        self.rev = self.rev.wrapping_add(1);
    }

    pub(crate) fn mutate<R>(&mut self, f: impl FnOnce(&mut Vec<ClipBookmark>) -> R) -> R {
        let out = f(&mut self.items);
        self.rev = self.rev.wrapping_add(1);
        out
    }
}

impl Deref for TrackedBookmarks {
    type Target = [ClipBookmark];

    fn deref(&self) -> &Self::Target {
        &self.items
    }
}

impl<'a> IntoIterator for &'a TrackedBookmarks {
    type Item = &'a ClipBookmark;
    type IntoIter = std::slice::Iter<'a, ClipBookmark>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}
