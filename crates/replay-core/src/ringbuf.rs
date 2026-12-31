use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::packet::{EncodedAudioPacket, EncodedVideoPacket};
use crate::time::{HNS_PER_SECOND, QpcTimestamp};

/// Compact per-frame index inside a contiguous GOP payload slab or temp spool file (32 bytes/frame).
#[derive(Clone, Copy, Debug)]
struct PacketIndexEntry {
    pts_hns: QpcTimestamp,
    dts_hns: QpcTimestamp,
    duration_hns: i64,
    is_keyframe: bool,
    offset: u32,
    len: u32,
}

/// RAII guard for a session's temporary spool directory.
/// Removed only after BOTH [`GopRingBuffer`] AND every live [`GopClipSnapshot`] holding spooled
/// `.gop` files have been dropped, preventing background clip-flush threads from losing files on
/// capture stop or restart.
#[derive(Debug)]
struct SpoolDirGuard {
    dir: PathBuf,
}

impl Drop for SpoolDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// RAII handle owning one temporary spooled `.gop` file on disk.
/// The file is automatically removed as soon as BOTH the ring buffer has evicted it AND any
/// concurrent background clip-flush snapshot holding a clone has finished reading it.
#[derive(Debug)]
struct SpoolFileGuard {
    path: PathBuf,
    _dir: Arc<SpoolDirGuard>,
}

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone, Debug)]
enum GopStorage {
    /// Currently-building active GOP (only 1 at a time in RAM, typically ~2–5 MiB).
    Building {
        bytes: Vec<u8>,
        entries: Vec<PacketIndexEntry>,
    },
    /// Completed GOP packed into a single contiguous RAM allocation (eliminates per-frame heap fragmentation).
    RamSlab {
        slab: Arc<Vec<u8>>,
        entries: Arc<[PacketIndexEntry]>,
    },
    /// Completed GOP spooled to a rolling temp file on SSD (~0 RAM footprint for video bytes).
    DiskSpool {
        file: Arc<SpoolFileGuard>,
        entries: Arc<[PacketIndexEntry]>,
    },
}

/// One IDR-aligned Group of Pictures stored in [`GopRingBuffer`].
#[derive(Debug)]
struct GopSegment {
    start_pts_hns: QpcTimestamp,
    end_pts_hns: QpcTimestamp,
    byte_len: usize,
    packet_count: usize,
    storage: GopStorage,
}

impl GopSegment {
    fn is_disk_spooled(&self) -> bool {
        matches!(self.storage, GopStorage::DiskSpool { .. })
    }
}

#[derive(Clone, Debug)]
enum SnapshotChunk {
    Ram {
        slab: Arc<Vec<u8>>,
        entries: Arc<[PacketIndexEntry]>,
    },
    Disk {
        file: Arc<SpoolFileGuard>,
        entries: Arc<[PacketIndexEntry]>,
    },
}

/// Zero-stall clip video snapshot captured instantaneously on the capture thread (clones only
/// cheap `Arc` handles) and materialized on the background `clip-flush` thread.
#[derive(Clone, Debug)]
pub struct GopClipSnapshot {
    end_qpc_hns: QpcTimestamp,
    chunks: Vec<SnapshotChunk>,
    first_pts_hns: Option<QpcTimestamp>,
    last_end_qpc_hns: Option<QpcTimestamp>,
    estimated_packets: usize,
}

/// Compact metadata for one encoded video packet visited via [`GopClipSnapshot::try_for_each_packet`].
#[derive(Clone, Copy, Debug)]
pub struct SnapshotPacketMeta {
    pub pts_hns: QpcTimestamp,
    pub dts_hns: QpcTimestamp,
    pub duration_hns: i64,
    pub is_keyframe: bool,
}

impl GopClipSnapshot {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.estimated_packets == 0 || self.chunks.is_empty()
    }

    #[must_use]
    pub const fn estimated_packets(&self) -> usize {
        self.estimated_packets
    }

    #[must_use]
    pub const fn start_qpc_hns(&self) -> Option<QpcTimestamp> {
        self.first_pts_hns
    }

    #[must_use]
    pub const fn end_qpc_hns(&self) -> Option<QpcTimestamp> {
        self.last_end_qpc_hns
    }

    /// Stream every snapshotted video packet in chronological order without materializing a
    /// `Vec<EncodedVideoPacket>` in RAM.
    ///
    /// `RamSlab` chunks are borrowed directly with zero copies; `DiskSpool` chunks reuse a single
    /// temporary GOP buffer (~2–5 MiB) across the entire clip so 3–20 minute `DiskLowRam` flushes
    /// stay strictly bounded in memory.
    pub fn try_for_each_packet<E>(
        &self,
        mut f: impl FnMut(SnapshotPacketMeta, &[u8]) -> Result<(), E>,
    ) -> Result<(), E>
    where
        E: From<io::Error>,
    {
        let mut disk_buf: Vec<u8> = Vec::new();
        for chunk in &self.chunks {
            match chunk {
                SnapshotChunk::Ram { slab, entries } => {
                    for e in entries.iter() {
                        if e.pts_hns <= self.end_qpc_hns {
                            let start = e.offset as usize;
                            let end = start.saturating_add(e.len as usize);
                            if end <= slab.len() {
                                f(
                                    SnapshotPacketMeta {
                                        pts_hns: e.pts_hns,
                                        dts_hns: e.dts_hns,
                                        duration_hns: e.duration_hns,
                                        is_keyframe: e.is_keyframe,
                                    },
                                    &slab[start..end],
                                )?;
                            }
                        }
                    }
                }
                SnapshotChunk::Disk { file, entries } => {
                    disk_buf.clear();
                    fs::File::open(&file.path)?.read_to_end(&mut disk_buf)?;
                    for e in entries.iter() {
                        if e.pts_hns <= self.end_qpc_hns {
                            let start = e.offset as usize;
                            let end = start.saturating_add(e.len as usize);
                            if end <= disk_buf.len() {
                                f(
                                    SnapshotPacketMeta {
                                        pts_hns: e.pts_hns,
                                        dts_hns: e.dts_hns,
                                        duration_hns: e.duration_hns,
                                        is_keyframe: e.is_keyframe,
                                    },
                                    &disk_buf[start..end],
                                )?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Materialize all snapshotted GOPs (reading any spooled `.gop` temp files sequentially)
    /// into [`EncodedVideoPacket`]s ready for zero-reencode MP4 muxing.
    pub fn materialize(&self) -> io::Result<Vec<EncodedVideoPacket>> {
        let mut out = Vec::with_capacity(self.estimated_packets);
        for chunk in &self.chunks {
            let owned_raw;
            let (bytes, entries): (&[u8], &[PacketIndexEntry]) = match chunk {
                SnapshotChunk::Ram { slab, entries } => (slab.as_slice(), entries.as_ref()),
                SnapshotChunk::Disk { file, entries } => {
                    owned_raw = fs::read(&file.path)?;
                    (&owned_raw, entries.as_ref())
                }
            };
            for e in entries {
                if e.pts_hns <= self.end_qpc_hns {
                    let start = e.offset as usize;
                    let end = start.saturating_add(e.len as usize);
                    if end <= bytes.len() {
                        out.push(EncodedVideoPacket {
                            pts_hns: e.pts_hns,
                            dts_hns: e.dts_hns,
                            duration_hns: e.duration_hns,
                            is_keyframe: e.is_keyframe,
                            data: Arc::from(&bytes[start..end]),
                        });
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Remove orphaned `session_*` ring cache directories left behind by any earlier abnormal exit.
pub fn cleanup_stale_ring_cache(cache_root: &Path) {
    let Ok(entries) = fs::read_dir(cache_root) else {
        return;
    };
    let my_prefix = format!("session_{}_", std::process::id());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("session_") && !name_str.starts_with(&my_prefix) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Bounded IDR-aligned compressed video ring buffer supporting both:
/// - **RAM Slab mode** (`spool_dir == None`): moves each completed GOP into one contiguous
///   `Arc<Vec<u8>>` slab with zero copies (1 allocation per GOP instead of 120–320/GOP, 0 B/s idle disk I/O).
/// - **Disk Cache Low-RAM mode** (`spool_dir == Some(dir)`): keeps only the single active 2s GOP
///   (~3–5 MiB) in RAM and spools completed GOPs to auto-cleaned rolling `.gop` files on SSD.
///
/// Evicts whole oldest GOPs whenever buffered span exceeds the configured lookback window
/// (plus one GOP safety margin) or total encoded bytes exceed `max_bytes`.
#[derive(Debug)]
pub struct GopRingBuffer {
    lookback_hns: i64,
    gop_margin_hns: i64,
    max_bytes: usize,
    spool_dir: Option<Arc<SpoolDirGuard>>,
    next_spool_seq: u64,
    gops: VecDeque<GopSegment>,
    total_bytes: usize,
    ram_bytes: usize,
    disk_bytes: usize,
    evicted_gops: u64,
    last_sealed_gop_bytes: usize,
    last_sealed_gop_packets: usize,
}

impl GopRingBuffer {
    /// Create a pure-RAM contiguous-slab GOP ring buffer covering `lookback_secs` (`15..=1200`)
    /// with a hard `max_bytes` safety ceiling.
    #[must_use]
    pub fn new(lookback_secs: u16, gop_secs: u8, max_bytes: usize) -> Self {
        Self::new_with_storage(lookback_secs, gop_secs, max_bytes, None)
    }

    /// Create a GOP ring buffer optionally backed by rolling temp `.gop` files in `spool_dir`
    /// (`Some(dir)` = Low-RAM Disk Cache mode; `None` = RAM-only contiguous slab mode).
    #[must_use]
    pub fn new_with_storage(
        lookback_secs: u16,
        gop_secs: u8,
        max_bytes: usize,
        spool_dir: Option<PathBuf>,
    ) -> Self {
        let verified_dir = spool_dir
            .filter(|dir| fs::create_dir_all(dir).is_ok())
            .map(|dir| Arc::new(SpoolDirGuard { dir }));
        let lookback_hns = i64::from(lookback_secs.max(1)) * HNS_PER_SECOND;
        let gop_margin_hns = i64::from(gop_secs.max(1)) * HNS_PER_SECOND * 2;
        Self {
            lookback_hns,
            gop_margin_hns,
            max_bytes: max_bytes.max(8 * 1024 * 1024),
            spool_dir: verified_dir,
            next_spool_seq: 0,
            gops: VecDeque::new(),
            total_bytes: 0,
            ram_bytes: 0,
            disk_bytes: 0,
            evicted_gops: 0,
            last_sealed_gop_bytes: 0,
            last_sealed_gop_packets: 0,
        }
    }

    /// Update buffer duration and RAM cap live without discarding already-buffered GOPs.
    /// Shortening evicts oldest GOPs immediately; lengthening retains existing history and grows.
    pub fn set_limits(&mut self, lookback_secs: u16, gop_secs: u8, max_bytes: usize) {
        self.lookback_hns = i64::from(lookback_secs.max(1)) * HNS_PER_SECOND;
        self.gop_margin_hns = i64::from(gop_secs.max(1)) * HNS_PER_SECOND * 2;
        self.max_bytes = max_bytes.max(8 * 1024 * 1024);
        self.evict_old_gops();
    }

    /// Compute a conservative default byte cap for `(lookback_secs, bitrate_mbps)`:
    /// expected payload * 1.5 headroom (minimum 32 MiB).
    #[must_use]
    pub fn recommended_max_bytes(lookback_secs: u16, bitrate_mbps: u32) -> usize {
        let payload_bytes =
            (u64::from(bitrate_mbps.max(1)) * 1_000_000 / 8) * u64::from(lookback_secs.max(1));
        let with_headroom = payload_bytes.saturating_mul(3) / 2;
        usize::try_from(with_headroom)
            .unwrap_or(usize::MAX)
            .max(32 * 1024 * 1024)
    }

    /// Seal the previously-active `Building` GOP into either a rolling `.gop` disk file
    /// (`DiskLowRam`) or a zero-copy contiguous `Arc<Vec<u8>>` slab (`RamOnly`).
    fn seal_back_gop(&mut self) {
        let Some(back) = self.gops.back_mut() else {
            return;
        };
        let GopStorage::Building { bytes, entries } = &mut back.storage else {
            return;
        };
        let mut raw_bytes = std::mem::take(bytes);
        let raw_entries = std::mem::take(entries);
        let byte_len = raw_bytes.len();
        let packet_count = raw_entries.len();
        if byte_len > 0 {
            self.last_sealed_gop_bytes = byte_len;
        }
        if packet_count > 0 {
            self.last_sealed_gop_packets = packet_count;
        }
        let entries_arc: Arc<[PacketIndexEntry]> = Arc::from(raw_entries);

        if let Some(ref dir_guard) = self.spool_dir {
            self.next_spool_seq = self.next_spool_seq.wrapping_add(1);
            let path = dir_guard
                .dir
                .join(format!("gop_{:08}.bin", self.next_spool_seq));
            if fs::write(&path, &raw_bytes).is_ok() {
                drop(raw_bytes);
                back.storage = GopStorage::DiskSpool {
                    file: Arc::new(SpoolFileGuard {
                        path,
                        _dir: Arc::clone(dir_guard),
                    }),
                    entries: entries_arc,
                };
                self.ram_bytes = self.ram_bytes.saturating_sub(byte_len);
                self.disk_bytes = self.disk_bytes.saturating_add(byte_len);
                return;
            }
        }

        // Pure-RAM slab mode (or fallback if temp disk write failed): move into Arc<Vec<u8>>
        // without copying in steady state, but reclaim excess capacity (>25% slack) from VBR
        // doubling bursts or action-to-menu bitrate drops so sealed slabs cannot bloat RSS past
        // `max_bytes`.
        if raw_bytes.capacity() > byte_len.saturating_add(byte_len >> 2) {
            raw_bytes.shrink_to_fit();
        }
        back.storage = GopStorage::RamSlab {
            slab: Arc::new(raw_bytes),
            entries: entries_arc,
        };
    }

    /// Push one encoded video packet. Non-keyframes arriving before the first IDR are dropped
    /// so every snapshot begins on a valid IDR keyframe.
    pub fn push(&mut self, packet: EncodedVideoPacket) {
        let pkt_bytes = packet.data.len();
        let Ok(pkt_len_u32) = u32::try_from(pkt_bytes) else {
            return;
        };
        let pkt_end = QpcTimestamp::from_hns(packet.pts_hns.as_hns() + packet.duration_hns.max(0));

        if packet.is_keyframe {
            self.seal_back_gop();
            // Pre-size the new Building GOP from the previous sealed GOP (+6.25% headroom for VBR
            // jitter, clamped to 64 KiB..=max_bytes) to avoid 7-8 doubling reallocs per GOP.
            let initial_bytes_cap = self
                .last_sealed_gop_bytes
                .saturating_add(self.last_sealed_gop_bytes >> 4)
                .clamp(64 * 1024, self.max_bytes)
                .max(pkt_bytes);
            let initial_entries_cap = self.last_sealed_gop_packets.clamp(16, 4096);
            let mut bytes = Vec::with_capacity(initial_bytes_cap);
            bytes.extend_from_slice(&packet.data);
            let entry = PacketIndexEntry {
                pts_hns: packet.pts_hns,
                dts_hns: packet.dts_hns,
                duration_hns: packet.duration_hns,
                is_keyframe: true,
                offset: 0,
                len: pkt_len_u32,
            };
            let mut entries = Vec::with_capacity(initial_entries_cap);
            entries.push(entry);
            self.gops.push_back(GopSegment {
                start_pts_hns: packet.pts_hns,
                end_pts_hns: pkt_end,
                byte_len: pkt_bytes,
                packet_count: 1,
                storage: GopStorage::Building { bytes, entries },
            });
            self.total_bytes += pkt_bytes;
            self.ram_bytes += pkt_bytes;
            self.evict_old_gops();
        } else if let Some(cur) = self.gops.back_mut()
            && let GopStorage::Building {
                ref mut bytes,
                ref mut entries,
            } = cur.storage
            && let Ok(offset) = u32::try_from(bytes.len())
        {
            bytes.extend_from_slice(&packet.data);
            entries.push(PacketIndexEntry {
                pts_hns: packet.pts_hns,
                dts_hns: packet.dts_hns,
                duration_hns: packet.duration_hns,
                is_keyframe: false,
                offset,
                len: pkt_len_u32,
            });
            cur.end_pts_hns = cur.end_pts_hns.max(pkt_end);
            cur.byte_len += pkt_bytes;
            cur.packet_count += 1;
            self.total_bytes += pkt_bytes;
            self.ram_bytes += pkt_bytes;
            self.evict_old_gops();
        }
    }

    fn evict_old_gops(&mut self) {
        while self.gops.len() > 1 {
            let span_exceeded = self.buffered_span_hns()
                > (self.lookback_hns + self.gop_margin_hns)
                && self.second_gop_still_covers_lookback();
            let bytes_exceeded = self.total_bytes > self.max_bytes;
            if !span_exceeded && !bytes_exceeded {
                break;
            }
            if let Some(old) = self.gops.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.byte_len);
                if old.is_disk_spooled() {
                    self.disk_bytes = self.disk_bytes.saturating_sub(old.byte_len);
                } else {
                    self.ram_bytes = self.ram_bytes.saturating_sub(old.byte_len);
                }
                self.evicted_gops += 1;
            }
        }
    }

    fn second_gop_still_covers_lookback(&self) -> bool {
        let Some(second) = self.gops.get(1) else {
            return false;
        };
        let Some(newest) = self.gops.back() else {
            return false;
        };
        newest
            .end_pts_hns
            .as_hns()
            .saturating_sub(second.start_pts_hns.as_hns())
            >= self.lookback_hns
    }

    fn buffered_span_hns(&self) -> i64 {
        let (Some(first), Some(last)) = (self.gops.front(), self.gops.back()) else {
            return 0;
        };
        last.end_pts_hns
            .as_hns()
            .saturating_sub(first.start_pts_hns.as_hns())
            .max(0)
    }

    /// Snapshot an IDR-aligned slice covering `[end_qpc_hns - pre_sec, end_qpc_hns]` with zero
    /// disk reads on the caller thread (clones only `Arc` handles to slabs / temp spool files).
    #[must_use]
    pub fn snapshot_window_lazy(&self, end_qpc_hns: QpcTimestamp, pre_sec: u16) -> GopClipSnapshot {
        if self.gops.is_empty() {
            return GopClipSnapshot {
                end_qpc_hns,
                chunks: Vec::new(),
                first_pts_hns: None,
                last_end_qpc_hns: None,
                estimated_packets: 0,
            };
        }
        let target_start_hns = end_qpc_hns
            .as_hns()
            .saturating_sub(i64::from(pre_sec.max(1)) * HNS_PER_SECOND);

        let mut start_gop_idx = 0_usize;
        for (idx, gop) in self.gops.iter().enumerate() {
            if gop.start_pts_hns.as_hns() <= target_start_hns {
                start_gop_idx = idx;
            } else {
                break;
            }
        }

        let mut chunks = Vec::with_capacity(self.gops.len().saturating_sub(start_gop_idx));
        let mut first_pts_hns: Option<QpcTimestamp> = None;
        let mut last_end_qpc_hns: Option<QpcTimestamp> = None;
        let mut estimated_packets = 0_usize;

        for gop in self.gops.iter().skip(start_gop_idx) {
            if gop.start_pts_hns > end_qpc_hns {
                break;
            }
            if first_pts_hns.is_none() {
                first_pts_hns = Some(gop.start_pts_hns);
            }
            let capped_end = if gop.end_pts_hns > end_qpc_hns {
                end_qpc_hns
            } else {
                gop.end_pts_hns
            };
            last_end_qpc_hns = Some(capped_end);
            estimated_packets += gop.packet_count;

            match &gop.storage {
                GopStorage::Building { bytes, entries } => {
                    chunks.push(SnapshotChunk::Ram {
                        slab: Arc::new(bytes.clone()),
                        entries: Arc::from(entries.as_slice()),
                    });
                }
                GopStorage::RamSlab { slab, entries } => {
                    chunks.push(SnapshotChunk::Ram {
                        slab: Arc::clone(slab),
                        entries: Arc::clone(entries),
                    });
                }
                GopStorage::DiskSpool { file, entries } => {
                    chunks.push(SnapshotChunk::Disk {
                        file: Arc::clone(file),
                        entries: Arc::clone(entries),
                    });
                }
            }
        }

        GopClipSnapshot {
            end_qpc_hns,
            chunks,
            first_pts_hns,
            last_end_qpc_hns,
            estimated_packets,
        }
    }

    /// Clear all buffered GOPs and remove any spooled temp files immediately.
    pub fn clear(&mut self) {
        self.gops.clear();
        self.total_bytes = 0;
        self.ram_bytes = 0;
        self.disk_bytes = 0;
        self.last_sealed_gop_bytes = 0;
        self.last_sealed_gop_packets = 0;
    }

    #[must_use]
    pub fn buffered_secs(&self) -> f64 {
        self.buffered_span_hns() as f64 / HNS_PER_SECOND as f64
    }

    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Encoded video bytes currently resident in process RAM (tiny ~2–5 MiB in Disk Cache mode).
    #[must_use]
    pub const fn ram_bytes(&self) -> usize {
        self.ram_bytes
    }

    /// Encoded video bytes currently spooled to rolling `.gop` files on disk.
    #[must_use]
    pub const fn disk_bytes(&self) -> usize {
        self.disk_bytes
    }

    #[must_use]
    pub fn gop_count(&self) -> usize {
        self.gops.len()
    }

    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Real-time effective encoded video bitrate in Mbps across the currently buffered span.
    #[must_use]
    pub fn effective_bitrate_mbps(&self) -> f64 {
        let secs = self.buffered_secs();
        if secs <= 0.05 {
            return 0.0;
        }
        (self.total_bytes as f64 * 8.0) / (secs * 1_000_000.0)
    }

    #[must_use]
    pub const fn evicted_gops(&self) -> u64 {
        self.evicted_gops
    }
}

impl Drop for GopRingBuffer {
    fn drop(&mut self) {
        self.gops.clear();
        // `spool_dir` is owned via `Arc<SpoolDirGuard>` and removed only once all
        // `GopClipSnapshot` handles referencing spooled `.gop` files are also dropped.
    }
}

/// Live bookmark marker recorded in memory on the shared QPC clock (`0 B/s` idle disk writes).
#[derive(Clone, Debug)]
pub struct BookmarkEntry {
    pub qpc_hns: QpcTimestamp,
    pub label: String,
    pub created_label: String,
}

/// Clip-relative bookmark persisted into `.wisp/bookmarks/<clip>.bookmarks.toml` when a clip is saved.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ClipBookmark {
    /// Seconds from the start of the saved MP4 clip.
    pub offset_secs: f64,
    pub label: String,
    pub created_label: String,
}

/// Bounded in-memory bookmark ring automatically pruned alongside the replay buffer window.
#[derive(Debug, Default)]
pub struct BookmarkRing {
    entries: VecDeque<BookmarkEntry>,
}

impl BookmarkRing {
    pub fn push(&mut self, entry: BookmarkEntry) {
        self.entries.push_back(entry);
    }

    /// Drop bookmarks older than `now_qpc_hns - retention_secs` so memory stays strictly bounded.
    pub fn prune_older_than(&mut self, now_qpc_hns: QpcTimestamp, retention_secs: u16) {
        let cutoff = now_qpc_hns
            .as_hns()
            .saturating_sub((i64::from(retention_secs.max(1)) + 10) * HNS_PER_SECOND);
        while let Some(front) = self.entries.front() {
            if front.qpc_hns.as_hns() < cutoff {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    /// Extract clip-relative bookmarks falling inside `[clip_start_hns ..= clip_end_hns]`.
    #[must_use]
    pub fn snapshot_for_clip(
        &self,
        clip_start_hns: QpcTimestamp,
        clip_end_hns: QpcTimestamp,
    ) -> Vec<ClipBookmark> {
        let mut out = Vec::new();
        for entry in &self.entries {
            if entry.qpc_hns >= clip_start_hns && entry.qpc_hns <= clip_end_hns {
                let offset_hns = entry
                    .qpc_hns
                    .as_hns()
                    .saturating_sub(clip_start_hns.as_hns())
                    .max(0);
                out.push(ClipBookmark {
                    offset_secs: offset_hns as f64 / HNS_PER_SECOND as f64,
                    label: entry.label.clone(),
                    created_label: entry.created_label.clone(),
                });
            }
        }
        out
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Consume bookmarks with `qpc_hns <= cutoff_qpc_hns` after a manual clip save resets the buffer.
    pub fn drain_up_to(&mut self, cutoff_qpc_hns: QpcTimestamp) {
        while let Some(front) = self.entries.front() {
            if front.qpc_hns <= cutoff_qpc_hns {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Bounded compressed AAC packet ring buffer aligned to the shared QPC 100ns timeline.
#[derive(Debug)]
pub struct AudioRingBuffer {
    retention_hns: i64,
    max_bytes: usize,
    packets: VecDeque<EncodedAudioPacket>,
    total_bytes: usize,
}

impl AudioRingBuffer {
    #[must_use]
    pub fn new(lookback_secs: u16, max_bytes: usize) -> Self {
        // Retain lookback + 6 seconds margin so audio always covers the full IDR-aligned video start.
        let retention_hns = (i64::from(lookback_secs.max(1)) + 6) * HNS_PER_SECOND;
        Self {
            retention_hns,
            max_bytes: max_bytes.max(512 * 1024),
            packets: VecDeque::new(),
            total_bytes: 0,
        }
    }

    /// Adjust audio ring retention and byte ceiling live without resetting buffered audio.
    pub fn set_limits(&mut self, lookback_secs: u16, max_bytes: usize) {
        self.retention_hns = (i64::from(lookback_secs.max(1)) + 6) * HNS_PER_SECOND;
        self.max_bytes = max_bytes.max(512 * 1024);
        self.evict_old_packets();
    }

    fn evict_old_packets(&mut self) {
        let Some(newest_ts) = self.packets.back().map(|p| p.pts_hns.as_hns()) else {
            return;
        };
        while self.packets.len() > 1 {
            let oldest_ts = self
                .packets
                .front()
                .map_or(newest_ts, |p| p.pts_hns.as_hns());
            let span_exceeded = newest_ts.saturating_sub(oldest_ts) > self.retention_hns;
            let bytes_exceeded = self.total_bytes > self.max_bytes;
            if !span_exceeded && !bytes_exceeded {
                break;
            }
            if let Some(old) = self.packets.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
            }
        }
    }

    pub fn push(&mut self, packet: EncodedAudioPacket) {
        // Maintain strictly non-decreasing PTS order so stale flushed frames from an encoder reset
        // or silence-skip transition can never corrupt clip alignment with backward timestamps.
        if self
            .packets
            .back()
            .is_some_and(|back| packet.pts_hns < back.pts_hns)
        {
            return;
        }
        let len = packet.data.len();
        self.packets.push_back(packet);
        self.total_bytes += len;
        self.evict_old_packets();
    }

    /// Snapshot all audio packets overlapping `[start_qpc_hns, end_qpc_hns]` in `O(log N + K)`
    /// time using binary search over the non-decreasing `pts_hns` invariant enforced by [`Self::push`].
    #[must_use]
    pub fn snapshot_range(
        &self,
        start_qpc_hns: QpcTimestamp,
        end_qpc_hns: QpcTimestamp,
    ) -> Vec<EncodedAudioPacket> {
        if self.packets.is_empty() || start_qpc_hns > end_qpc_hns {
            return Vec::new();
        }
        let (Some(first), Some(last)) = (self.packets.front(), self.packets.back()) else {
            return Vec::new();
        };
        if end_qpc_hns < first.pts_hns || start_qpc_hns > last.pts_hns {
            return Vec::new();
        }

        let start_idx = if start_qpc_hns <= first.pts_hns {
            0
        } else {
            self.packets.partition_point(|p| p.pts_hns < start_qpc_hns)
        };
        let end_idx = if end_qpc_hns >= last.pts_hns {
            self.packets.len()
        } else {
            self.packets.partition_point(|p| p.pts_hns <= end_qpc_hns)
        };
        if start_idx >= end_idx {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(end_idx - start_idx);
        let (front, back) = self.packets.as_slices();
        let front_len = front.len();
        if end_idx <= front_len {
            out.extend_from_slice(&front[start_idx..end_idx]);
        } else if start_idx >= front_len {
            out.extend_from_slice(&back[start_idx - front_len..end_idx - front_len]);
        } else {
            out.extend_from_slice(&front[start_idx..]);
            out.extend_from_slice(&back[..end_idx - front_len]);
        }
        out
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.total_bytes = 0;
    }

    /// Consume all audio packets at or before `cutoff_qpc_hns` while keeping any newer post-clip packets.
    pub fn drain_up_to(&mut self, cutoff_qpc_hns: QpcTimestamp) {
        while let Some(front) = self.packets.front() {
            if front.pts_hns <= cutoff_qpc_hns {
                if let Some(old) = self.packets.pop_front() {
                    self.total_bytes = self.total_bytes.saturating_sub(old.data.len());
                }
            } else {
                break;
            }
        }
    }

    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn mk_pkt(sec: i64, frame_in_sec: i64, is_keyframe: bool, size: usize) -> EncodedVideoPacket {
        let step = HNS_PER_SECOND / 60;
        let ts = QpcTimestamp::from_hns(sec * HNS_PER_SECOND + frame_in_sec * step);
        EncodedVideoPacket {
            pts_hns: ts,
            dts_hns: ts,
            duration_hns: step,
            is_keyframe,
            data: Arc::from(vec![if is_keyframe { 0x65 } else { 0x41 }; size]),
        }
    }

    #[test]
    fn discards_leading_non_keyframes_and_slices_on_idr_boundaries() {
        let mut ring = GopRingBuffer::new(60, 2, 200 * 1024 * 1024);
        // Leading P-frames before first IDR must be dropped.
        ring.push(mk_pkt(0, 0, false, 1000));
        ring.push(mk_pkt(0, 1, false, 1000));
        assert_eq!(ring.gop_count(), 0);
        assert_eq!(ring.total_bytes(), 0);

        // Push 10 seconds of 1-second GOPs (10 frames/sec simulated).
        for sec in 0..10_i64 {
            ring.push(mk_pkt(sec, 0, true, 4000));
            for f in 1..10_i64 {
                ring.push(mk_pkt(sec, f, false, 1000));
            }
        }
        assert_eq!(ring.gop_count(), 10);

        let snap = ring
            .snapshot_window_lazy(QpcTimestamp::from_hns(9 * HNS_PER_SECOND + 500_000), 3)
            .materialize()
            .expect("materialize snapshot");
        assert!(!snap.is_empty());
        assert!(snap[0].is_keyframe, "snapshot must start on IDR keyframe");
        assert!(snap[0].pts_hns.as_hns() <= 6 * HNS_PER_SECOND + 500_000);
    }

    #[test]
    fn evicts_old_gops_across_30s_60s_180s_and_enforces_byte_cap() {
        for lookback in [30_u16, 60, 180] {
            let max_bytes = GopRingBuffer::recommended_max_bytes(lookback, 20);
            let mut ring = GopRingBuffer::new(lookback, 2, max_bytes);
            // Push lookback + 15 seconds (2s GOPs).
            for sec in 0..i64::from(lookback + 15) {
                ring.push(mk_pkt(sec, 0, sec % 2 == 0, 10_000));
            }
            assert!(
                ring.buffered_secs() >= f64::from(lookback),
                "ring should cover full {lookback}s lookback, got {:.1}s",
                ring.buffered_secs()
            );
            assert!(
                ring.buffered_secs() <= f64::from(lookback) + 6.5,
                "ring should evict old GOPs near {lookback}s, got {:.1}s",
                ring.buffered_secs()
            );
            assert!(ring.evicted_gops() > 0);
        }

        // Strict byte cap test (8 MiB floor).
        let mut small = GopRingBuffer::new(60, 1, 8 * 1024 * 1024);
        for sec in 0..20_i64 {
            small.push(mk_pkt(sec, 0, true, 1024 * 1024));
        }
        assert!(small.total_bytes() <= 8 * 1024 * 1024);
    }

    #[test]
    fn audio_ring_snapshots_exact_video_range() {
        let mut ring = AudioRingBuffer::new(60, 4 * 1024 * 1024);
        for i in 0..100_i64 {
            ring.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(i * 200_000),
                duration_hns: 200_000,
                data: Arc::from(vec![0xAA; 256]),
            });
        }
        let snap = ring.snapshot_range(
            QpcTimestamp::from_hns(2_000_000),
            QpcTimestamp::from_hns(4_000_000),
        );
        assert_eq!(snap.len(), 11);
        assert_eq!(snap[0].pts_hns.as_hns(), 2_000_000);
        assert_eq!(snap.last().unwrap().pts_hns.as_hns(), 4_000_000);
    }

    #[test]
    fn gop_ring_handles_20min_buffer_live_resize_and_bookmark_offsets() {
        let max_bytes = GopRingBuffer::recommended_max_bytes(1200, 20);
        let mut ring = GopRingBuffer::new(1200, 2, max_bytes);
        for sec in 0..1215_i64 {
            ring.push(mk_pkt(sec, 0, sec % 2 == 0, 12_000));
        }
        assert!(ring.buffered_secs() >= 1200.0);
        assert!(ring.buffered_secs() <= 1206.5);
        assert!(ring.effective_bitrate_mbps() > 0.0);

        // Live shorten from 20m -> 60s evicts old GOPs immediately without wiping recent tail.
        ring.set_limits(60, 2, GopRingBuffer::recommended_max_bytes(60, 20));
        assert!(ring.buffered_secs() >= 60.0);
        assert!(ring.buffered_secs() <= 66.5);

        let mut marks = BookmarkRing::default();
        marks.push(BookmarkEntry {
            qpc_hns: QpcTimestamp::from_hns(5 * HNS_PER_SECOND),
            label: "Old".into(),
            created_label: "21:00:05".into(),
        });
        marks.push(BookmarkEntry {
            qpc_hns: QpcTimestamp::from_hns(1142 * HNS_PER_SECOND + 5_000_000),
            label: "Clutch".into(),
            created_label: "21:19:02".into(),
        });
        marks.prune_older_than(QpcTimestamp::from_hns(1220 * HNS_PER_SECOND), 1200);
        assert_eq!(marks.len(), 1);

        let clip_marks = marks.snapshot_for_clip(
            QpcTimestamp::from_hns(1100 * HNS_PER_SECOND),
            QpcTimestamp::from_hns(1200 * HNS_PER_SECOND),
        );
        assert_eq!(clip_marks.len(), 1);
        assert_eq!(clip_marks[0].label, "Clutch");
        assert!((clip_marks[0].offset_secs - 42.5).abs() < 0.001);
    }

    #[test]
    fn disk_spooled_ring_keeps_ram_minimal_and_survives_concurrent_eviction() {
        let dir =
            std::env::temp_dir().join(format!("clipping_vid_app_ring_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let mut ring = GopRingBuffer::new_with_storage(15, 2, 64 * 1024 * 1024, Some(dir.clone()));
        for sec in 0..20_i64 {
            ring.push(mk_pkt(sec, 0, sec % 2 == 0, 50_000));
            ring.push(mk_pkt(sec, 1, false, 20_000));
        }

        // Only the single active building GOP should reside in RAM; finished GOPs live on disk!
        assert!(
            ring.disk_bytes() > 500_000,
            "expected finished GOPs on disk"
        );
        assert!(
            ring.ram_bytes() < 150_000,
            "expected < 150 KB RAM in disk-spool mode, got {}",
            ring.ram_bytes()
        );

        // Take lazy snapshot, then immediately clear/evict the ring — Arc<SpoolFileGuard> must keep files readable!
        let snap =
            ring.snapshot_window_lazy(QpcTimestamp::from_hns(19 * HNS_PER_SECOND + 500_000), 10);
        ring.clear();
        assert_eq!(ring.total_bytes(), 0);
        assert_eq!(ring.disk_bytes(), 0);

        let pkts = snap
            .materialize()
            .expect("snapshot must materialize even after ring clear");
        assert!(pkts.len() >= 18);
        assert!(pkts[0].is_keyframe);
        drop(snap);
        drop(ring);

        assert!(
            !dir.exists(),
            "spool directory should clean up cleanly on drop"
        );
    }

    #[test]
    fn buffer_consumption_resets_rings_without_breaking_active_snapshot_or_next_gop() {
        let dir = std::env::temp_dir().join(format!(
            "clipping_vid_app_consume_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);

        let mut vring = GopRingBuffer::new_with_storage(30, 2, 64 * 1024 * 1024, Some(dir.clone()));
        for sec in 0..10_i64 {
            vring.push(mk_pkt(sec, 0, sec % 2 == 0, 12_000));
            vring.push(mk_pkt(sec, 1, false, 4_000));
        }
        let end_qpc = QpcTimestamp::from_hns(9 * HNS_PER_SECOND + 500_000);
        let snap = vring.snapshot_window_lazy(end_qpc, 10);
        let snap_end = snap.end_qpc_hns().expect("snapshot end");

        // Consume video buffer immediately (as done on manual LONG/SHORT clip save).
        vring.clear();
        assert_eq!(vring.gop_count(), 0);
        assert_eq!(vring.total_bytes(), 0);
        assert_eq!(vring.buffered_secs(), 0.0);

        // Background flush snapshot MUST still materialize all disk-spooled GOPs safely!
        let pkts = snap
            .materialize()
            .expect("snapshot must materialize even after ring clear");
        assert!(!pkts.is_empty());
        assert!(pkts[0].is_keyframe);

        // Subsequent P-frame without IDR is ignored; next fresh IDR starts clean post-save clip.
        vring.push(mk_pkt(10, 1, false, 4_000));
        assert_eq!(vring.gop_count(), 0);
        vring.push(mk_pkt(11, 0, true, 12_000));
        vring.push(mk_pkt(11, 1, false, 4_000));
        assert_eq!(vring.gop_count(), 1);
        let second = vring
            .snapshot_window_lazy(QpcTimestamp::from_hns(12 * HNS_PER_SECOND), 30)
            .materialize()
            .expect("materialize second snapshot");
        assert_eq!(second.len(), 2);
        assert!(
            second[0].pts_hns > snap_end,
            "second clip must contain only fresh footage after first clip"
        );

        // Audio & bookmark `drain_up_to` consume <= cutoff and preserve newer post-clip packets.
        let mut aring = AudioRingBuffer::new(30, 4 * 1024 * 1024);
        for sec in 0..12_i64 {
            aring.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(sec * HNS_PER_SECOND),
                duration_hns: 213_333,
                data: Arc::from(vec![0xBB; 128]),
            });
        }
        aring.drain_up_to(snap_end);
        let rem = aring.snapshot_range(
            QpcTimestamp::from_hns(0),
            QpcTimestamp::from_hns(20 * HNS_PER_SECOND),
        );
        assert_eq!(rem.len(), 2);
        assert_eq!(rem[0].pts_hns.as_hns(), 10 * HNS_PER_SECOND);
        assert_eq!(aring.total_bytes(), 256);

        let mut marks = BookmarkRing::default();
        marks.push(BookmarkEntry {
            qpc_hns: QpcTimestamp::from_hns(4 * HNS_PER_SECOND),
            label: "Old".into(),
            created_label: "00:00:04".into(),
        });
        marks.push(BookmarkEntry {
            qpc_hns: QpcTimestamp::from_hns(11 * HNS_PER_SECOND),
            label: "Fresh".into(),
            created_label: "00:00:11".into(),
        });
        marks.drain_up_to(snap_end);
        assert_eq!(marks.len(), 1);

        drop(vring);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_ring_enforces_monotonic_pts_and_isolated_stem_byte_cap() {
        let cap = 1_536 * 1024;
        let mut ring = AudioRingBuffer::new(60, cap);
        ring.push(EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(5 * HNS_PER_SECOND),
            duration_hns: 213_333,
            data: Arc::from(vec![0xAA; 128]),
        });
        // Out-of-order stale packet from before silence skip must be dropped.
        ring.push(EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(HNS_PER_SECOND),
            duration_hns: 213_333,
            data: Arc::from(vec![0xBB; 128]),
        });
        ring.push(EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(6 * HNS_PER_SECOND),
            duration_hns: 213_333,
            data: Arc::from(vec![0xCC; 128]),
        });
        let snap = ring.snapshot_range(
            QpcTimestamp::from_hns(0),
            QpcTimestamp::from_hns(10 * HNS_PER_SECOND),
        );
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].pts_hns.as_hns(), 5 * HNS_PER_SECOND);
        assert_eq!(snap[1].pts_hns.as_hns(), 6 * HNS_PER_SECOND);

        // Verify 1.5 MiB byte ceiling is honored (not overridden by old 2 MiB floor).
        for i in 0..200_i64 {
            ring.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns((10 + i) * 213_333 + 6 * HNS_PER_SECOND),
                duration_hns: 213_333,
                data: Arc::from(vec![0xDD; 16 * 1024]),
            });
        }
        assert!(ring.total_bytes() <= cap);
    }

    #[test]
    fn audio_ring_snapshot_range_binary_search_matches_linear_scan_across_edges_and_wrap() {
        let mut ring = AudioRingBuffer::new(10, 512 * 1024);

        // Empty ring returns empty.
        assert!(
            ring.snapshot_range(QpcTimestamp::from_hns(0), QpcTimestamp::from_hns(100))
                .is_empty()
        );

        // Force `VecDeque` wrap-around by pushing + evicting past retention window.
        for i in 0..120_i64 {
            ring.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(i * HNS_PER_SECOND / 2),
                duration_hns: 213_333,
                data: Arc::from(vec![(i & 0xFF) as u8; 32]),
            });
        }
        // Append duplicate equal timestamps and a backward timestamp (must be rejected).
        let last_ts = ring.packets.back().unwrap().pts_hns.as_hns();
        for tag in [0xE1_u8, 0xE2, 0xE3] {
            ring.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(last_ts + 500_000),
                duration_hns: 213_333,
                data: Arc::from(vec![tag; 32]),
            });
        }
        ring.push(EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(last_ts),
            duration_hns: 213_333,
            data: Arc::from(vec![0xFF; 32]),
        });
        ring.push(EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(last_ts + 2_000_000),
            duration_hns: 213_333,
            data: Arc::from(vec![0xF0; 32]),
        });

        let first_ts = ring.packets.front().unwrap().pts_hns.as_hns();
        let end_ts = ring.packets.back().unwrap().pts_hns.as_hns();
        let dup_ts = last_ts + 500_000;

        let queries = [
            // Out-of-range before & after
            (0, first_ts - 1),
            (end_ts + 1, end_ts + 1_000_000),
            // Inverted range
            (end_ts, first_ts),
            // Exact single-point hits on first, last, and duplicates
            (first_ts, first_ts),
            (end_ts, end_ts),
            (dup_ts, dup_ts),
            // Interior gap with 0 hits
            (dup_ts + 1, end_ts - 1),
            // Exact full span and wider-than-ring span
            (first_ts, end_ts),
            (first_ts - 1_000_000, end_ts + 1_000_000),
            // Partial spans straddling duplicates and ring wrap boundary
            (first_ts + 1_000_000, dup_ts),
            (dup_ts, end_ts),
            (first_ts + 2_000_000, dup_ts - 1),
        ];

        for (s, e) in queries {
            let start = QpcTimestamp::from_hns(s);
            let end = QpcTimestamp::from_hns(e);
            let got = ring.snapshot_range(start, end);
            let expected: Vec<EncodedAudioPacket> = ring
                .packets
                .iter()
                .filter(|p| p.pts_hns >= start && p.pts_hns <= end)
                .cloned()
                .collect();
            assert_eq!(got.len(), expected.len(), "length mismatch for [{s}, {e}]");
            for (g, ex) in got.iter().zip(expected.iter()) {
                assert_eq!(g.pts_hns, ex.pts_hns);
                assert_eq!(g.data.as_ref(), ex.data.as_ref());
            }
        }
    }

    #[test]
    fn ram_slab_seals_zero_copy_presizes_next_gop_and_survives_eviction() {
        let mut ring = GopRingBuffer::new(15, 2, 16 * 1024 * 1024);

        // Build GOP 0 (320 KiB across 7 frames: exact 80->160->320 KiB capacity fit, <=25% slack)
        // with distinct payload bytes.
        let mut expected_gop0: Vec<Vec<u8>> = Vec::new();
        for f in 0..7_i64 {
            let size = if f == 0 { 80 * 1024 } else { 40 * 1024 };
            let payload = vec![(0x10 + f) as u8; size];
            expected_gop0.push(payload.clone());
            let step = HNS_PER_SECOND / 60;
            let ts = QpcTimestamp::from_hns(f * step);
            ring.push(EncodedVideoPacket {
                pts_hns: ts,
                dts_hns: ts,
                duration_hns: step,
                is_keyframe: f == 0,
                data: Arc::from(payload),
            });
        }
        let building_ptr = match &ring.gops.back().expect("gop 0").storage {
            GopStorage::Building { bytes, .. } => {
                assert!(
                    bytes.capacity() <= bytes.len().saturating_add(bytes.len() >> 2),
                    "expected GOP 0 capacity within 25% slack before seal"
                );
                bytes.as_ptr()
            }
            _ => panic!("expected Building storage before seal"),
        };

        // Pushing GOP 1's keyframe seals GOP 0 in place (zero-copy Arc<Vec<u8>> move)
        // and adaptively pre-sizes GOP 1's Building buffer from GOP 0's byte length.
        ring.push(mk_pkt(2, 0, true, 50 * 1024));
        let sealed_ptr = match &ring.gops.front().expect("sealed gop 0").storage {
            GopStorage::RamSlab { slab, .. } => slab.as_ptr(),
            _ => panic!("expected RamSlab after seal"),
        };
        assert_eq!(
            sealed_ptr, building_ptr,
            "RamSlab seal must move the Vec buffer without copying payload bytes"
        );

        let gop1_cap = match &ring.gops.back().expect("building gop 1").storage {
            GopStorage::Building { bytes, .. } => bytes.capacity(),
            _ => panic!("expected Building storage for gop 1"),
        };
        let expected_min_cap = 320 * 1024;
        assert!(
            gop1_cap >= expected_min_cap && gop1_cap <= ring.max_bytes(),
            "expected adaptive pre-sized capacity >= {expected_min_cap} and <= max_bytes, got {gop1_cap}"
        );

        // Take a lazy snapshot, then force eviction of GOP 0 and clear the ring.
        let snap = ring.snapshot_window_lazy(QpcTimestamp::from_hns(3 * HNS_PER_SECOND), 15);
        for sec in (4..40_i64).step_by(2) {
            ring.push(mk_pkt(sec, 0, true, 1024 * 1024));
        }
        assert!(ring.evicted_gops() > 0);
        ring.clear();
        assert_eq!(ring.gop_count(), 0);
        assert_eq!(ring.total_bytes(), 0);
        assert_eq!(ring.ram_bytes(), 0);

        // Snapshot must still yield exact original bytes via both streaming and materialize.
        let mut streamed: Vec<Vec<u8>> = Vec::new();
        snap.try_for_each_packet(|_meta, data| -> io::Result<()> {
            streamed.push(data.to_vec());
            Ok(())
        })
        .expect("stream snapshot");
        assert_eq!(streamed.len(), expected_gop0.len() + 1);
        for (i, exp) in expected_gop0.iter().enumerate() {
            assert_eq!(&streamed[i], exp, "streamed packet {i} mismatch");
        }
        let materialized = snap.materialize().expect("materialize snapshot");
        assert_eq!(materialized.len(), streamed.len());
        for (pkt, exp) in materialized.iter().zip(streamed.iter()) {
            assert_eq!(pkt.data.as_ref(), exp.as_slice());
        }
    }

    #[test]
    fn ram_slab_steady_state_gops_seal_zero_copy_without_reallocation() {
        let mut ring = GopRingBuffer::new(15, 2, 16 * 1024 * 1024);

        // Seed GOP 0 at 512 KiB (128 KiB IDR + 12 * 32 KiB P-frames).
        ring.push(mk_pkt(0, 0, true, 128 * 1024));
        for f in 1..=12_i64 {
            ring.push(mk_pkt(0, f, false, 32 * 1024));
        }

        // GOP 1 starts pre-sized at 512 KiB + 6.25% = 544 KiB.
        ring.push(mk_pkt(2, 0, true, 128 * 1024));
        let (gop1_initial_ptr, gop1_initial_cap) = match &ring.gops.back().expect("gop 1").storage {
            GopStorage::Building { bytes, .. } => (bytes.as_ptr(), bytes.capacity()),
            _ => panic!("expected Building storage for gop 1"),
        };
        assert_eq!(gop1_initial_cap, 512 * 1024 + ((512 * 1024) >> 4));
        for f in 1..=12_i64 {
            ring.push(mk_pkt(2, f, false, 32 * 1024));
        }
        // Zero reallocation during build.
        let (gop1_pre_seal_ptr, gop1_pre_seal_cap) = match &ring.gops.back().expect("gop 1").storage
        {
            GopStorage::Building { bytes, .. } => (bytes.as_ptr(), bytes.capacity()),
            _ => panic!("expected Building storage for gop 1"),
        };
        assert_eq!(gop1_pre_seal_ptr, gop1_initial_ptr);
        assert_eq!(gop1_pre_seal_cap, gop1_initial_cap);

        // Seal GOP 1 by starting GOP 2 (same predicted capacity = 544 KiB).
        ring.push(mk_pkt(4, 0, true, 128 * 1024));
        match &ring.gops[1].storage {
            GopStorage::RamSlab { slab, .. } => {
                assert_eq!(slab.len(), 512 * 1024);
                assert_eq!(
                    slab.as_ptr(),
                    gop1_initial_ptr,
                    "steady-state GOP 1 must seal zero-copy without reallocation"
                );
                assert_eq!(slab.capacity(), gop1_initial_cap);
            }
            _ => panic!("expected RamSlab for sealed gop 1"),
        }

        // GOP 2 is slightly smaller (~87.5%: 448 KiB vs 544 KiB cap -> ~21.4% slack <= 25%)
        // and must also seal zero-copy without reallocation.
        let (gop2_initial_ptr, gop2_initial_cap) = match &ring.gops.back().expect("gop 2").storage {
            GopStorage::Building { bytes, .. } => (bytes.as_ptr(), bytes.capacity()),
            _ => panic!("expected Building storage for gop 2"),
        };
        for f in 1..=10_i64 {
            ring.push(mk_pkt(4, f, false, 32 * 1024));
        }
        ring.push(mk_pkt(6, 0, true, 128 * 1024));
        match &ring.gops[2].storage {
            GopStorage::RamSlab { slab, .. } => {
                assert_eq!(slab.len(), 448 * 1024);
                assert_eq!(
                    slab.as_ptr(),
                    gop2_initial_ptr,
                    "steady-state GOP 2 within 25% slack must seal zero-copy"
                );
                assert_eq!(slab.capacity(), gop2_initial_cap);
            }
            _ => panic!("expected RamSlab for sealed gop 2"),
        }
    }

    #[test]
    fn ram_slab_shrinks_excess_capacity_after_action_to_menu_bitrate_drop() {
        let mut ring = GopRingBuffer::new(15, 2, 16 * 1024 * 1024);

        // Large 2 MiB action GOP 0 (256 KiB IDR + 28 * 64 KiB P-frames).
        ring.push(mk_pkt(0, 0, true, 256 * 1024));
        for f in 1..=28_i64 {
            ring.push(mk_pkt(0, f, false, 64 * 1024));
        }

        // Sudden drop to a tiny 32 KiB menu GOP 1 (pre-allocated at ~2.125 MiB from GOP 0).
        let step = HNS_PER_SECOND / 60;
        let p0 = vec![0xA1_u8; 16 * 1024];
        let p1 = vec![0xB2_u8; 16 * 1024];
        ring.push(EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(2 * HNS_PER_SECOND),
            dts_hns: QpcTimestamp::from_hns(2 * HNS_PER_SECOND),
            duration_hns: step,
            is_keyframe: true,
            data: Arc::from(p0.clone()),
        });
        ring.push(EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(2 * HNS_PER_SECOND + step),
            dts_hns: QpcTimestamp::from_hns(2 * HNS_PER_SECOND + step),
            duration_hns: step,
            is_keyframe: false,
            data: Arc::from(p1.clone()),
        });
        let pre_seal_cap = match &ring.gops.back().expect("gop 1").storage {
            GopStorage::Building { bytes, .. } => bytes.capacity(),
            _ => panic!("expected Building storage for gop 1"),
        };
        assert!(
            pre_seal_cap >= 2 * 1024 * 1024,
            "expected GOP 1 to pre-allocate >= 2 MiB from GOP 0, got {pre_seal_cap}"
        );

        // Seal GOP 1 by pushing GOP 2's keyframe.
        ring.push(mk_pkt(4, 0, true, 16 * 1024));
        let gop1 = &ring.gops[1];
        let byte_len = gop1.byte_len;
        assert_eq!(byte_len, 32 * 1024);
        match &gop1.storage {
            GopStorage::RamSlab { slab, .. } => {
                assert_eq!(slab.len(), byte_len);
                assert!(
                    slab.capacity() <= byte_len + (byte_len >> 2),
                    "tiny sealed GOP must not pin multi-MB slab: cap={} len={}",
                    slab.capacity(),
                    byte_len
                );
            }
            _ => panic!("expected RamSlab for sealed gop 1"),
        }

        // Verify shrunk slab still materializes intact payload bytes.
        let pkts = ring
            .snapshot_window_lazy(QpcTimestamp::from_hns(3 * HNS_PER_SECOND), 1)
            .materialize()
            .expect("materialize tiny gop 1");
        assert_eq!(pkts.len(), 2);
        assert_eq!(pkts[0].data.as_ref(), p0.as_slice());
        assert_eq!(pkts[1].data.as_ref(), p1.as_slice());
    }

    #[test]
    fn ram_slab_shrinks_excess_capacity_after_vbr_doubling_burst() {
        let mut ring = GopRingBuffer::new(15, 2, 32 * 1024 * 1024);

        // Steady-state 1 MiB GOP 0 (128 KiB IDR + 14 * 64 KiB P-frames).
        ring.push(mk_pkt(0, 0, true, 128 * 1024));
        for f in 1..=14_i64 {
            ring.push(mk_pkt(0, f, false, 64 * 1024));
        }

        // GOP 1 pre-sizes at 1024 KiB + 6.25% = 1088 KiB. Push 1152 KiB (+12.5% VBR burst)
        // so Vec::extend_from_slice triggers a 2x doubling to ~2176 KiB (>25% slack).
        let step = HNS_PER_SECOND / 60;
        let mut expected_gop1: Vec<Vec<u8>> = Vec::new();
        for f in 0..=16_i64 {
            let size = if f == 0 { 128 * 1024 } else { 64 * 1024 };
            let payload = vec![(0xC0 + f) as u8; size];
            expected_gop1.push(payload.clone());
            let ts = QpcTimestamp::from_hns(2 * HNS_PER_SECOND + f * step);
            ring.push(EncodedVideoPacket {
                pts_hns: ts,
                dts_hns: ts,
                duration_hns: step,
                is_keyframe: f == 0,
                data: Arc::from(payload),
            });
        }
        let (pre_seal_len, pre_seal_cap) = match &ring.gops.back().expect("gop 1").storage {
            GopStorage::Building { bytes, .. } => (bytes.len(), bytes.capacity()),
            _ => panic!("expected Building storage for gop 1"),
        };
        assert_eq!(pre_seal_len, 1152 * 1024);
        assert!(
            pre_seal_cap > pre_seal_len + (pre_seal_len >> 2),
            "expected VBR burst to double Vec capacity past 25% slack: cap={pre_seal_cap} len={pre_seal_len}"
        );

        // Seal GOP 1 by pushing GOP 2's keyframe; excess doubled capacity must be reclaimed.
        ring.push(mk_pkt(4, 0, true, 128 * 1024));
        match &ring.gops[1].storage {
            GopStorage::RamSlab { slab, .. } => {
                assert_eq!(slab.len(), pre_seal_len);
                assert!(
                    slab.capacity() <= pre_seal_len + (pre_seal_len >> 2),
                    "VBR burst sealed GOP must reclaim >25% slack: cap={} len={}",
                    slab.capacity(),
                    pre_seal_len
                );
            }
            _ => panic!("expected RamSlab for sealed gop 1"),
        }

        // Verify shrunk VBR burst GOP materializes intact payload bytes.
        let pkts = ring
            .snapshot_window_lazy(QpcTimestamp::from_hns(3 * HNS_PER_SECOND), 1)
            .materialize()
            .expect("materialize burst gop 1");
        assert_eq!(pkts.len(), expected_gop1.len());
        for (pkt, exp) in pkts.iter().zip(expected_gop1.iter()) {
            assert_eq!(pkt.data.as_ref(), exp.as_slice());
        }
    }

    #[test]
    fn clear_resets_adaptive_gop_sizing_hints() {
        let mut ring = GopRingBuffer::new(15, 2, 32 * 1024 * 1024);

        // Seal a large 2 MiB, 60-frame GOP 0 (160 KiB IDR + 59 * 32 KiB P-frames).
        ring.push(mk_pkt(0, 0, true, 160 * 1024));
        for f in 1..60_i64 {
            ring.push(mk_pkt(0, f, false, 32 * 1024));
        }
        ring.push(mk_pkt(2, 0, true, 64 * 1024));
        assert_eq!(ring.last_sealed_gop_bytes, 2 * 1024 * 1024);
        assert_eq!(ring.last_sealed_gop_packets, 60);

        ring.clear();
        assert_eq!(ring.last_sealed_gop_bytes, 0);
        assert_eq!(ring.last_sealed_gop_packets, 0);

        // Next GOP after clear must start from the baseline floors (64 KiB / 16 entries),
        // not the stale 2 MiB / 60-frame hint from before clear.
        ring.push(mk_pkt(4, 0, true, 16 * 1024));
        match &ring.gops.back().expect("post-clear gop").storage {
            GopStorage::Building { bytes, entries } => {
                assert_eq!(bytes.capacity(), 64 * 1024);
                assert_eq!(entries.capacity(), 16);
            }
            _ => panic!("expected Building storage after clear"),
        }
    }
}
