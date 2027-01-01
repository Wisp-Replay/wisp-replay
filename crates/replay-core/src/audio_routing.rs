//! Pure-Rust Phase 3 (`P3-01`) audio isolation domain types, category routing policy,
//! depth-bounded minimal disjoint process-tree root selection, capture manifest, and
//! selective-remix safety validation.
//!
//! Zero Windows COM/WinRT dependencies live here so ownership rules, PID-reuse guards,
//! ambiguity detection, and selective-export invariants stay fast and deterministic
//! under `cargo test`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Seven addressable MP4 AAC-LC audio categories for Phase 3 multi-track recording.
///
/// `MasterMix` and `DesktopAll` are aggregate tracks that overlap the isolated stems.
/// Selective remix exports must consume only isolated stems (`Game`, `VoiceChat`,
/// `Browsers`, `Music`, `Microphone`).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum AudioTrackCategory {
    MasterMix,
    DesktopAll,
    Game,
    VoiceChat,
    Browsers,
    Music,
    Microphone,
}

impl AudioTrackCategory {
    /// All seven tracks in canonical MP4 mux order.
    pub const ALL: [Self; 7] = [
        Self::MasterMix,
        Self::DesktopAll,
        Self::Game,
        Self::VoiceChat,
        Self::Browsers,
        Self::Music,
        Self::Microphone,
    ];

    /// The four per-application isolated categories captured via WASAPI Process Loopback.
    pub const ISOLATED_APP_CATEGORIES: [Self; 4] =
        [Self::Game, Self::VoiceChat, Self::Browsers, Self::Music];

    /// Canonical MP4 `hdlr` track label (`handler_name`).
    #[must_use]
    pub const fn handler_name(self) -> &'static str {
        match self {
            Self::MasterMix => "MasterMix",
            Self::DesktopAll => "DesktopAll",
            Self::Game => "Game",
            Self::VoiceChat => "VoiceChat",
            Self::Browsers => "Browsers",
            Self::Music => "Music",
            Self::Microphone => "Microphone",
        }
    }

    /// Parse a canonical MP4 `hdlr` label back into an [`AudioTrackCategory`].
    #[must_use]
    pub fn from_handler_name(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "mastermix" | "master" | "mix" => Some(Self::MasterMix),
            "desktopall" | "desktop" | "systemsound" | "system" => Some(Self::DesktopAll),
            "game" => Some(Self::Game),
            "voicechat" | "voice" | "chat" => Some(Self::VoiceChat),
            "browsers" | "browser" => Some(Self::Browsers),
            "music" => Some(Self::Music),
            "microphone" | "mic" => Some(Self::Microphone),
            _ => None,
        }
    }

    /// True if this category is an overlapping aggregate (`MasterMix` or `DesktopAll`).
    #[must_use]
    pub const fn is_aggregate(self) -> bool {
        matches!(self, Self::MasterMix | Self::DesktopAll)
    }

    /// True if this category is an isolated per-application render category.
    #[must_use]
    pub const fn is_isolated_app(self) -> bool {
        matches!(
            self,
            Self::Game | Self::VoiceChat | Self::Browsers | Self::Music
        )
    }
}

/// Process-tree filter mode passed to `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum LoopbackMode {
    /// Capture only the target PID and its OS-covered child tree.
    IncludeProcessTree,
    /// Capture all desktop render audio except the target PID and its OS-covered child tree.
    ExcludeProcessTree,
}

/// Stable process identity key combining OS PID and creation timestamp (`GetProcessTimes`
/// `FILETIME` in 100-nanosecond ticks) so Windows PID reuse cannot link unrelated processes.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ProcessKey {
    pub pid: u32,
    pub creation_time_100ns: u64,
}

/// Snapshot metadata for an OS process obtained strictly via `CreateToolhelp32Snapshot`
/// and `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    /// Creation timestamp in 100 ns FILETIME ticks (`0` if unavailable due to privilege limit).
    pub creation_time_100ns: u64,
    pub exe_name: String,
    pub exe_path: Option<String>,
    pub parent_pid: Option<u32>,
}

impl ProcessIdentity {
    /// Stable `(pid, creation_time_100ns)` key.
    #[must_use]
    pub const fn key(&self) -> ProcessKey {
        ProcessKey {
            pid: self.pid,
            creation_time_100ns: self.creation_time_100ns,
        }
    }

    /// Lowercased executable basename (e.g. `"discord.exe"`).
    #[must_use]
    pub fn normalized_exe_name(&self) -> String {
        normalize_exe_name(&self.exe_name)
    }
}

/// Normalize an executable name or full path to a lowercased basename.
#[must_use]
pub fn normalize_exe_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    base.to_ascii_lowercase()
}

/// Verify that `parent` is a plausible direct OS parent of `child`, guarding against
/// Windows PID reuse where an exited parent's PID was recycled by a younger process.
#[must_use]
pub fn is_valid_direct_parent(parent: &ProcessIdentity, child: &ProcessIdentity) -> bool {
    if parent.pid == 0 || child.pid == 0 || parent.pid == child.pid {
        return false;
    }
    if child.parent_pid != Some(parent.pid) {
        return false;
    }
    // If both timestamps are known, a true parent must have been created no later than its child.
    if parent.creation_time_100ns > 0
        && child.creation_time_100ns > 0
        && parent.creation_time_100ns > child.creation_time_100ns
    {
        return false;
    }
    true
}

/// Windows WASAPI `AudioSessionState` mirror.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AudioSessionState {
    Active,
    Inactive,
    Expired,
}

/// Active or inactive audio session discovered via `IAudioSessionManager2` on one `eRender` endpoint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AudioSessionRecord {
    pub endpoint_id: String,
    pub endpoint_name: String,
    pub process: ProcessIdentity,
    pub state: AudioSessionState,
    pub is_system_sounds: bool,
    pub is_uwp_host: bool,
}

/// Provenance and isolation confidence for a captured category stream.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SourceConfidence {
    /// Single unambiguous isolated process root verified.
    IsolatedVerified,
    /// Multiple unrelated disjoint roots summed cleanly into one category (e.g. Chrome + Firefox).
    MultiProcessGrouped { root_pids: Vec<u32> },
    /// Process may mix multiple logical sources (e.g. Spotify web tab in Chrome or in-game voice).
    SharedProcessAmbiguous { reason: String },
    /// Category could not be isolated (e.g. `E_ACCESSDENIED` on elevated/PPL target or API failure).
    Unavailable { reason: String },
}

/// Bitflag annotations for one 10 ms QPC-aligned [`StemFrame`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StemFrameFlags(u8);

impl StemFrameFlags {
    pub const NONE: Self = Self(0);
    /// Frame contains silence (explicit `AUDCLNT_BUFFERFLAGS_SILENT` or zero energy).
    pub const SILENT: Self = Self(1 << 0);
    /// Frame was zero-filled to bridge a sparse/quiet interval or `audiodg.exe` attach gap.
    pub const GAP_FILLED: Self = Self(1 << 1);
    /// Upstream WASAPI signaled `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`.
    pub const DISCONTINUITY: Self = Self(1 << 2);
    /// Upstream WASAPI signaled `AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR`; PTS extrapolated.
    pub const TIMESTAMP_ESTIMATED: Self = Self(1 << 3);

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Exact 10 ms stereo sample frame count at 48 kHz for one [`StemFrame`].
pub const STEM_FRAME_SAMPLES: usize = 480;

/// Shared static silence buffer backing zero-allocation silent and gap-filled [`StemFrame`]s.
pub static SILENCE_STEM_FRAME: [[f32; 2]; STEM_FRAME_SAMPLES] = [[0.0, 0.0]; STEM_FRAME_SAMPLES];

/// One fixed 10 ms (480 stereo frames @ 48 kHz) QPC-aligned audio stem chunk.
#[derive(Clone, Debug, PartialEq)]
pub struct StemFrame {
    pub category: AudioTrackCategory,
    pub pts_qpc_hns: i64,
    pub duration_hns: i64,
    pub pcm_48k_stereo_f32: Cow<'static, [[f32; 2]]>,
    pub flags: StemFrameFlags,
}

impl StemFrame {
    /// Construct a zero-allocation silent 10 ms [`StemFrame`] borrowing [`SILENCE_STEM_FRAME`].
    #[must_use]
    pub const fn silent(
        category: AudioTrackCategory,
        pts_qpc_hns: i64,
        duration_hns: i64,
        flags: StemFrameFlags,
    ) -> Self {
        Self {
            category,
            pts_qpc_hns,
            duration_hns,
            pcm_48k_stereo_f32: Cow::Borrowed(&SILENCE_STEM_FRAME),
            flags,
        }
    }
}

/// Metadata for an active Windows audio render endpoint observed during capture.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EndpointMetadata {
    pub id: String,
    pub name: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub is_float: bool,
    pub is_default_console: bool,
    pub is_default_comms: bool,
    pub driver_info: Option<String>,
}

/// Observed OS build metadata for diagnostic & matrix evidence.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OsEvidence {
    pub product_name: String,
    pub display_version: String,
    pub build_number: String,
    pub ubr: u32,
    pub arch: String,
}

/// Half-open QPC interval `[start_qpc_hns, end_qpc_hns)` during which a category had audio.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedInterval {
    pub start_qpc_hns: i64,
    pub end_qpc_hns: i64,
}

/// Manifest entry for one addressable category.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CategoryManifestEntry {
    pub category: AudioTrackCategory,
    pub root_pids: Vec<u32>,
    pub processes: Vec<ProcessIdentity>,
    pub confidence: SourceConfidence,
    pub active_intervals: Vec<ObservedInterval>,
}

/// Lifecycle & sync telemetry counters accumulated during a capture session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleTelemetry {
    pub restarts_recovered: u64,
    pub device_swaps_recovered: u64,
    pub max_recovery_ms: f64,
    pub dropped_packets: u64,
    pub invalidation_count: u64,
    pub discontinuity_count: u64,
    pub timestamp_error_count: u64,
    pub qpc_gap_bridged_count: u64,
    pub max_qpc_gap_ms: f64,
}

/// Immutable provenance manifest capturing exact OS, endpoint, process-tree, confidence,
/// and uncategorized-sound evidence for a multi-track session or saved clip.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureManifest {
    pub os: OsEvidence,
    pub endpoints: Vec<EndpointMetadata>,
    pub categories: BTreeMap<AudioTrackCategory, CategoryManifestEntry>,
    pub uncategorized_in_desktop: bool,
    pub uncategorized_processes: Vec<String>,
    pub telemetry: LifecycleTelemetry,
}

/// Configurable executable & process-tree classification policy.
///
/// Precedence order:
/// 1. Explicit per-PID override (`pid_overrides`)
/// 2. Explicit user per-executable override (`overrides`)
/// 3. Active captured game process (`active_game_process`)
/// 4. Built-in category allowlists (`VoiceChat`, `Browsers`, `Music`, `Game`)
/// 5. Uncategorized -> `DesktopAll` only
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CategoryPolicy {
    /// Explicit per-PID -> isolated app category overrides (highest precedence).
    #[serde(default)]
    pub pid_overrides: BTreeMap<u32, AudioTrackCategory>,
    /// User-configured executable name (lowercased) -> isolated app category overrides.
    pub overrides: BTreeMap<String, AudioTrackCategory>,
    /// Currently captured foreground/target game process key.
    pub active_game_process: Option<ProcessKey>,
    pub voice_chat_exes: BTreeSet<String>,
    pub browser_exes: BTreeSet<String>,
    pub music_exes: BTreeSet<String>,
    pub known_game_exes: BTreeSet<String>,
    /// Games known to mix built-in team voice inside the game process itself.
    pub in_game_voice_exes: BTreeSet<String>,
    /// Optional explicit shared-process ambiguity annotations keyed by lowercased exe name.
    pub shared_process_hints: BTreeMap<String, String>,
    /// Wisp's own PID so self-rendered sidetone / preview never enters app stems.
    pub self_pid: Option<u32>,
}

impl Default for CategoryPolicy {
    fn default() -> Self {
        let to_set = |items: &[&str]| -> BTreeSet<String> {
            items.iter().map(|s| (*s).to_string()).collect()
        };

        Self {
            pid_overrides: BTreeMap::new(),
            overrides: BTreeMap::new(),
            active_game_process: None,
            voice_chat_exes: to_set(&[
                "discord.exe",
                "discordptb.exe",
                "discordcanary.exe",
                "ts3client_win64.exe",
                "ts3client_win32.exe",
                "ts5client.exe",
                "teamspeak.exe",
                "teamspeak-client.exe",
                "mumble.exe",
                "guilded.exe",
                "revolt.exe",
                "zoom.exe",
                "ms-teams.exe",
                "teams.exe",
                "ventrilo.exe",
            ]),
            browser_exes: to_set(&[
                "chrome.exe",
                "msedge.exe",
                "firefox.exe",
                "brave.exe",
                "vivaldi.exe",
                "opera.exe",
                "opera_gx.exe",
                "arc.exe",
                "zen.exe",
                "librewolf.exe",
                "waterfox.exe",
            ]),
            music_exes: to_set(&[
                "spotify.exe",
                "applemusic.exe",
                "tidal.exe",
                "youtube music desktop app.exe",
                "ytmdesktop.exe",
                "foobar2000.exe",
                "vlc.exe",
                "winamp.exe",
                "musicbee.exe",
                "aimp.exe",
                "itunes.exe",
            ]),
            known_game_exes: to_set(&[
                "valorant-win64-shipping.exe",
                "riot client.exe",
                "riotclientservices.exe",
                "riotclientux.exe",
                "riotclientuxrender.exe",
                "cs2.exe",
                "r5apex.exe",
                "r5apex_dx12.exe",
                "overwatch.exe",
                "fortniteclient-win64-shipping.exe",
                "league of legends.exe",
                "dota2.exe",
                "cod.exe",
                "destiny2.exe",
                "rainbowsix.exe",
                "tslgame.exe",
                "marvel-win64-shipping.exe",
                "deadlock.exe",
                "project8.exe",
            ]),
            in_game_voice_exes: to_set(&[
                "valorant-win64-shipping.exe",
                "cs2.exe",
                "r5apex.exe",
                "r5apex_dx12.exe",
                "overwatch.exe",
                "fortniteclient-win64-shipping.exe",
                "cod.exe",
                "rainbowsix.exe",
            ]),
            shared_process_hints: BTreeMap::new(),
            self_pid: None,
        }
    }
}

impl CategoryPolicy {
    /// Pin a specific OS PID to an isolated app category (highest precedence).
    pub fn set_pid_override(&mut self, pid: u32, category: AudioTrackCategory) {
        if pid != 0 && category.is_isolated_app() {
            self.pid_overrides.insert(pid, category);
        }
    }

    /// Add or update a user per-executable override (normalized to lowercase basename).
    /// Non-app aggregate/mic categories are ignored to preserve invariant safety.
    pub fn set_override(&mut self, exe_name: &str, category: AudioTrackCategory) {
        if category.is_isolated_app() {
            self.overrides
                .insert(normalize_exe_name(exe_name), category);
        }
    }

    /// Classify a single process without walking ancestors.
    #[must_use]
    pub fn classify_single(&self, proc: &ProcessIdentity) -> Option<AudioTrackCategory> {
        classify_chain(&[proc], self)
    }

    fn classify_allowlist(&self, proc: &ProcessIdentity) -> Option<AudioTrackCategory> {
        let exe = proc.normalized_exe_name();
        if self.voice_chat_exes.contains(&exe) {
            return Some(AudioTrackCategory::VoiceChat);
        }
        if self.browser_exes.contains(&exe) {
            return Some(AudioTrackCategory::Browsers);
        }
        if self.music_exes.contains(&exe) {
            return Some(AudioTrackCategory::Music);
        }
        if self.known_game_exes.contains(&exe) {
            return Some(AudioTrackCategory::Game);
        }
        None
    }

    /// Check whether a process carries a shared-process ambiguity reason.
    #[must_use]
    pub fn ambiguity_reason_for(
        &self,
        proc: &ProcessIdentity,
        category: AudioTrackCategory,
        is_uwp_host: bool,
    ) -> Option<String> {
        let exe = proc.normalized_exe_name();
        if let Some(hint) = self.shared_process_hints.get(&exe) {
            return Some(hint.clone());
        }
        if is_uwp_host || exe == "applicationframehost.exe" {
            return Some(format!(
                "UWP packaged host ({}) may aggregate multiple app views",
                proc.exe_name
            ));
        }
        if category == AudioTrackCategory::Game && self.in_game_voice_exes.contains(&exe) {
            return Some(format!(
                "in-game team voice inside {} shares the Game process and cannot be removed separately",
                proc.exe_name
            ));
        }
        None
    }
}

/// Planned WASAPI process-loopback targets for one enabled category.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CategoryTargetPlan {
    pub category: AudioTrackCategory,
    /// Minimal disjoint root PIDs (at depth 0 or depth 1 from each rendering PID) to capture.
    pub root_pids: Vec<u32>,
    /// All active audio-rendering processes attributed to this category.
    pub matched_processes: Vec<ProcessIdentity>,
    pub confidence: SourceConfidence,
}

/// Complete reconciliation plan produced by [`resolve_category_plan`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RoutingPlan {
    /// Only enabled isolated app categories that currently have >= 1 active session appear here.
    pub targets: BTreeMap<AudioTrackCategory, CategoryTargetPlan>,
    /// True when at least one active non-self render session did not map to any isolated category.
    pub uncategorized_in_desktop: bool,
    /// Sorted unique executable names of active uncategorized processes.
    pub uncategorized_processes: Vec<String>,
    /// Active sessions skipped because they belong to Wisp itself (`policy.self_pid`).
    pub self_excluded_pids: Vec<u32>,
}

/// Walk verified parent links starting at `start_pid` (`[self, parent, grandparent, ...]`).
fn verified_ancestor_chain<'a>(
    start_pid: u32,
    by_pid: &HashMap<u32, &'a ProcessIdentity>,
) -> Vec<&'a ProcessIdentity> {
    let mut chain = Vec::new();
    let mut visited = HashSet::new();
    let mut cur_pid = start_pid;
    for _ in 0..16 {
        if !visited.insert(cur_pid) {
            break;
        }
        let Some(&proc_info) = by_pid.get(&cur_pid) else {
            break;
        };
        chain.push(proc_info);
        let Some(ppid) = proc_info.parent_pid else {
            break;
        };
        let Some(&parent_info) = by_pid.get(&ppid) else {
            break;
        };
        if !is_valid_direct_parent(parent_info, proc_info) {
            break;
        }
        cur_pid = ppid;
    }
    chain
}

/// Classify a session process using its verified ancestor chain, honoring strict precedence:
/// user override (anywhere in chain, child wins) > active game process > allowlist (child wins).
fn classify_chain(
    chain: &[&ProcessIdentity],
    policy: &CategoryPolicy,
) -> Option<AudioTrackCategory> {
    // Pass 0: explicit per-PID overrides (childmost match wins).
    for proc_info in chain {
        if let Some(&cat) = policy.pid_overrides.get(&proc_info.pid)
            && cat.is_isolated_app()
        {
            return Some(cat);
        }
    }
    // Pass 1: explicit user overrides (childmost match wins).
    for proc_info in chain {
        let exe = proc_info.normalized_exe_name();
        if let Some(&cat) = policy.overrides.get(&exe)
            && cat.is_isolated_app()
        {
            return Some(cat);
        }
    }
    // Pass 2: active captured game process key.
    if let Some(active_game) = policy.active_game_process {
        for proc_info in chain {
            if active_game.pid == proc_info.pid
                && (active_game.creation_time_100ns == 0
                    || proc_info.creation_time_100ns == 0
                    || active_game.creation_time_100ns == proc_info.creation_time_100ns)
            {
                return Some(AudioTrackCategory::Game);
            }
        }
    }
    // Pass 3: built-in category allowlists (childmost match wins so a specific game or voice app
    // launched by a browser or launcher is never stolen by its parent).
    for proc_info in chain {
        if let Some(cat) = policy.classify_allowlist(proc_info) {
            return Some(cat);
        }
    }
    None
}

/// Resolve active WASAPI audio sessions and process topology into a minimal, disjoint,
/// depth-bounded (`<= 1` hop) process-loopback capture plan.
///
/// Key invariants enforced:
/// - **Zero-cost when unused**: categories not in `enabled_categories`, or with zero active
///   sessions, emit zero target roots (`0` allocated `IAudioClient` handles).
/// - **Depth-1 Windows process-loopback cap**: empirically, Windows `INCLUDE_TARGET_PROCESS_TREE`
///   captures direct children (depth 1) and can miss grandchildren (depth 2). Classification walks
///   the full verified ancestor chain, while root selection never climbs more than 1 hop above any
///   audio-rendering PID.
/// - **No cross-category leakage**: a direct parent is selected as a shared root only when every
///   active audio-rendering child under that parent belongs to the same category.
/// - **No double-capture**: no selected root is a verified direct child of another selected root.
/// - **PID-reuse safety**: parent links are accepted only when `parent.creation_time <= child.creation_time`.
#[must_use]
pub fn resolve_category_plan(
    processes: &[ProcessIdentity],
    sessions: &[AudioSessionRecord],
    policy: &CategoryPolicy,
    enabled_categories: &BTreeSet<AudioTrackCategory>,
) -> RoutingPlan {
    let mut by_pid: HashMap<u32, &ProcessIdentity> = HashMap::with_capacity(processes.len());
    for p in processes {
        by_pid.insert(p.pid, p);
    }
    for s in sessions {
        by_pid
            .entry(s.process.pid)
            .and_modify(|existing| {
                if existing.creation_time_100ns == 0 && s.process.creation_time_100ns > 0 {
                    *existing = &s.process;
                }
            })
            .or_insert(&s.process);
    }

    let mut plan = RoutingPlan::default();
    let mut uncategorized_set: BTreeSet<String> = BTreeSet::new();
    let mut self_excluded: BTreeSet<u32> = BTreeSet::new();

    // Map each active rendering PID -> Option<AudioTrackCategory> (None = uncategorized).
    let mut rendering_category: HashMap<u32, Option<AudioTrackCategory>> = HashMap::new();
    let mut category_render_pids: BTreeMap<AudioTrackCategory, Vec<u32>> = BTreeMap::new();
    let mut category_ambiguities: BTreeMap<AudioTrackCategory, Vec<String>> = BTreeMap::new();

    for session in sessions {
        if session.state != AudioSessionState::Active || session.is_system_sounds {
            continue;
        }
        let pid = session.process.pid;
        if pid == 0 {
            continue;
        }
        let chain = verified_ancestor_chain(pid, &by_pid);
        if let Some(self_pid) = policy.self_pid
            && chain.iter().any(|p| p.pid == self_pid)
        {
            self_excluded.insert(pid);
            continue;
        }

        let cat = classify_chain(&chain, policy);
        // If multiple sessions share a PID across endpoints, keep one unique PID entry.
        if let std::collections::hash_map::Entry::Vacant(entry) = rendering_category.entry(pid) {
            entry.insert(cat);
            match cat {
                Some(c) if c.is_isolated_app() => {
                    category_render_pids.entry(c).or_default().push(pid);
                    for p in &chain {
                        if let Some(reason) = policy.ambiguity_reason_for(p, c, session.is_uwp_host)
                        {
                            let list = category_ambiguities.entry(c).or_default();
                            if !list.contains(&reason) {
                                list.push(reason);
                            }
                            break;
                        }
                    }
                }
                _ => {
                    plan.uncategorized_in_desktop = true;
                    uncategorized_set.insert(session.process.normalized_exe_name());
                }
            }
        }
    }

    plan.self_excluded_pids = self_excluded.into_iter().collect();
    plan.uncategorized_processes = uncategorized_set.into_iter().collect();

    // Track for every parent PID which categories (including None = uncategorized) have active
    // direct rendering children under it, so lifting to a parent can never capture another category.
    let mut parent_child_categories: HashMap<u32, HashSet<Option<AudioTrackCategory>>> =
        HashMap::new();
    let mut parent_child_counts: HashMap<(u32, AudioTrackCategory), usize> = HashMap::new();
    for (&rpid, &rcat) in &rendering_category {
        if let Some(&rproc) = by_pid.get(&rpid)
            && let Some(ppid) = rproc.parent_pid
            && let Some(&pproc) = by_pid.get(&ppid)
            && is_valid_direct_parent(pproc, rproc)
        {
            parent_child_categories
                .entry(ppid)
                .or_default()
                .insert(rcat);
            if let Some(c) = rcat {
                *parent_child_counts.entry((ppid, c)).or_insert(0) += 1;
            }
        }
    }

    for &cat in &AudioTrackCategory::ISOLATED_APP_CATEGORIES {
        if !enabled_categories.contains(&cat) {
            continue;
        }
        let Some(render_pids) = category_render_pids.get(&cat) else {
            continue;
        };
        if render_pids.is_empty() {
            continue;
        }

        let render_set: HashSet<u32> = render_pids.iter().copied().collect();
        let mut candidate_roots: BTreeSet<u32> = BTreeSet::new();

        for &rpid in render_pids {
            let mut chosen = rpid;
            if let Some(&rproc) = by_pid.get(&rpid)
                && let Some(ppid) = rproc.parent_pid
                && Some(ppid) != policy.self_pid
                && let Some(&pproc) = by_pid.get(&ppid)
                && is_valid_direct_parent(pproc, rproc)
            {
                let parent_pure_for_cat = parent_child_categories
                    .get(&ppid)
                    .is_some_and(|cats| cats.len() == 1 && cats.contains(&Some(cat)));
                let parent_itself_other = rendering_category
                    .get(&ppid)
                    .is_some_and(|pc| *pc != Some(cat));
                let parent_chain = verified_ancestor_chain(ppid, &by_pid);
                let parent_cat = classify_chain(&parent_chain, policy);
                let parent_is_same_cat_or_rendering =
                    render_set.contains(&ppid) || parent_cat == Some(cat);
                let sibling_count = parent_child_counts.get(&(ppid, cat)).copied().unwrap_or(0);

                // Lift at most 1 hop (depth 1) when parent is pure for `cat` AND either
                // parent also renders (prevents parent+child double capture) or multiple
                // sibling workers share this same-category parent (e.g. browser/Electron).
                if parent_pure_for_cat
                    && !parent_itself_other
                    && parent_is_same_cat_or_rendering
                    && (render_set.contains(&ppid) || sibling_count >= 2)
                {
                    chosen = ppid;
                }
            }
            candidate_roots.insert(chosen);
        }

        // Final disjointness pass: drop any root whose verified direct parent is also selected
        // (depth-1 tree inclusion already captures direct children).
        let final_roots: Vec<u32> = candidate_roots
            .iter()
            .copied()
            .filter(|&pid| {
                let Some(&proc_info) = by_pid.get(&pid) else {
                    return true;
                };
                let Some(ppid) = proc_info.parent_pid else {
                    return true;
                };
                if !candidate_roots.contains(&ppid) {
                    return true;
                }
                let Some(&pproc) = by_pid.get(&ppid) else {
                    return true;
                };
                !is_valid_direct_parent(pproc, proc_info)
            })
            .collect();

        let mut matched_processes: Vec<ProcessIdentity> = render_pids
            .iter()
            .filter_map(|pid| by_pid.get(pid).map(|p| (*p).clone()))
            .collect();
        matched_processes.sort_by_key(|p| p.pid);

        let confidence = if let Some(reasons) = category_ambiguities.get(&cat) {
            SourceConfidence::SharedProcessAmbiguous {
                reason: reasons.join("; "),
            }
        } else if final_roots.len() > 1 {
            SourceConfidence::MultiProcessGrouped {
                root_pids: final_roots.clone(),
            }
        } else {
            SourceConfidence::IsolatedVerified
        };

        plan.targets.insert(
            cat,
            CategoryTargetPlan {
                category: cat,
                root_pids: final_roots,
                matched_processes,
                confidence,
            },
        );
    }

    plan
}

/// Request to export a selective post-save remix (e.g. muting `VoiceChat` or `Music`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectiveRemixRequest {
    pub selected_sources: Vec<AudioTrackCategory>,
    /// True once the user has confirmed the UI disclosure when uncategorized sounds exist.
    pub uncategorized_loss_acknowledged: bool,
}

/// Audit result returned by [`validate_selective_remix_plan`] when safe to export.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectiveRemixAudit {
    pub validated_stems: Vec<AudioTrackCategory>,
    pub uncategorized_excluded: bool,
    pub ambiguity_warnings: Vec<(AudioTrackCategory, String)>,
}

/// Safety errors blocking an unsafe selective remix export.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum RemixPlanError {
    #[error(
        "aggregate track {category:?} is forbidden in a selective remix (risk of leaking muted audio)"
    )]
    AggregateTrackForbidden { category: AudioTrackCategory },
    #[error(
        "uncategorized desktop audio ({processes}) was captured in DesktopAll; user confirmation is required before exporting isolated stems only",
        processes = uncategorized_processes.join(", ")
    )]
    UncategorizedLossDisclosureRequired {
        uncategorized_processes: Vec<String>,
    },
}

/// Validate that a selective post-save remix never consumes aggregate tracks (`MasterMix` /
/// `DesktopAll`) and requires explicit disclosure confirmation whenever uncategorized desktop
/// sound was present in `DesktopAll`.
pub fn validate_selective_remix_plan(
    request: &SelectiveRemixRequest,
    manifest: &CaptureManifest,
) -> Result<SelectiveRemixAudit, RemixPlanError> {
    let mut unique_stems = BTreeSet::new();
    for &src in &request.selected_sources {
        if src.is_aggregate() {
            return Err(RemixPlanError::AggregateTrackForbidden { category: src });
        }
        unique_stems.insert(src);
    }

    if manifest.uncategorized_in_desktop && !request.uncategorized_loss_acknowledged {
        return Err(RemixPlanError::UncategorizedLossDisclosureRequired {
            uncategorized_processes: manifest.uncategorized_processes.clone(),
        });
    }

    let mut ambiguity_warnings = Vec::new();
    for &stem in &unique_stems {
        if let Some(entry) = manifest.categories.get(&stem)
            && let SourceConfidence::SharedProcessAmbiguous { ref reason } = entry.confidence
        {
            ambiguity_warnings.push((stem, reason.clone()));
        }
    }

    Ok(SelectiveRemixAudit {
        validated_stems: unique_stems.into_iter().collect(),
        uncategorized_excluded: manifest.uncategorized_in_desktop,
        ambiguity_warnings,
    })
}

/// Canonical `<clips_dir>/.wisp/audio/<clip_stem>.audio.json` sidecar path storing a saved
/// clip's [`CaptureManifest`].
#[must_use]
pub fn audio_manifest_sidecar_path(clip_path: &Path) -> PathBuf {
    let parent = match clip_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let stem = clip_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string());
    parent
        .join(crate::WISP_METADATA_DIR)
        .join(crate::AUDIO_MANIFESTS_SUBDIR)
        .join(format!("{stem}.audio.json"))
}

/// Legacy root `<clips_dir>/<clip_filename>.audio.json` sidecar path (e.g. `<stem>.mp4.audio.json`).
#[must_use]
pub fn legacy_audio_manifest_sidecar_path(clip_path: &Path) -> PathBuf {
    let mut os = clip_path.as_os_str().to_os_string();
    os.push(".audio.json");
    PathBuf::from(os)
}

/// Alternate legacy root `<clips_dir>/<clip_stem>.audio.json` sidecar path.
#[must_use]
pub fn legacy_stem_audio_manifest_sidecar_path(clip_path: &Path) -> PathBuf {
    let parent = match clip_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let stem = clip_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string());
    parent.join(format!("{stem}.audio.json"))
}

/// Locate an existing audio manifest sidecar for `clip_path`, checking canonical
/// `.wisp/audio/<stem>.audio.json` first and falling back to legacy root paths.
#[must_use]
pub fn find_audio_manifest_sidecar_path(clip_path: &Path) -> Option<PathBuf> {
    let canonical = audio_manifest_sidecar_path(clip_path);
    if canonical.is_file() {
        return Some(canonical);
    }
    let legacy_full = legacy_audio_manifest_sidecar_path(clip_path);
    if legacy_full.is_file() {
        return Some(legacy_full);
    }
    let legacy_stem = legacy_stem_audio_manifest_sidecar_path(clip_path);
    legacy_stem.is_file().then_some(legacy_stem)
}

/// Metadata for a single audio track probed from a saved MP4 clip for the Post-Save Remixer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipAudioTrackInfo {
    pub index: usize,
    pub label: String,
    pub category: Option<AudioTrackCategory>,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_secs: f64,
    pub confidence: Option<SourceConfidence>,
    /// True if this track is an overlapping aggregate (`MasterMix` / `DesktopAll`) excluded
    /// from selective remix exports.
    pub is_aggregate: bool,
}

/// Complete multi-track audio probe result for a saved clip opened in Library -> Clips.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClipRemixProbe {
    pub tracks: Vec<ClipAudioTrackInfo>,
    pub manifest: Option<CaptureManifest>,
    pub uncategorized_in_desktop: bool,
    pub uncategorized_processes: Vec<String>,
}

impl ClipRemixProbe {
    /// True when the clip has at least two audio tracks (legacy 2-track or 7-track per-app).
    #[must_use]
    pub fn supports_remix(&self) -> bool {
        self.tracks.len() >= 2
    }

    /// True when the clip contains canonical 7-track isolated stems (`Game` / `VoiceChat` / etc.).
    #[must_use]
    pub fn has_isolated_app_stems(&self) -> bool {
        self.tracks
            .iter()
            .any(|t| t.category.is_some_and(AudioTrackCategory::is_isolated_app))
    }
}

/// Time range `[start_secs, end_secs]` on a single isolated track where audio is muted or
/// attenuated (with smooth 15 ms cosine crossfade ramps at both edges so edits never click).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemixMuteRegion {
    pub start_secs: f32,
    pub end_secs: f32,
    /// Linear gain multiplier inside this region (`0.0` = cut/mute, e.g. `0.25` = -12 dB duck).
    #[serde(default)]
    pub gain: f32,
}

impl RemixMuteRegion {
    /// Smooth raised-cosine edge ramp length (15 ms) preventing clicks on cut/duck boundaries.
    pub const CROSSFADE_SECS: f64 = 0.015;

    #[must_use]
    pub fn mute(start_secs: f32, end_secs: f32) -> Self {
        let (s, e) = if start_secs <= end_secs {
            (start_secs.max(0.0), end_secs.max(0.0))
        } else {
            (end_secs.max(0.0), start_secs.max(0.0))
        };
        Self {
            start_secs: s,
            end_secs: e,
            gain: 0.0,
        }
    }

    #[must_use]
    pub fn duck(start_secs: f32, end_secs: f32, gain: f32) -> Self {
        let mut r = Self::mute(start_secs, end_secs);
        r.gain = gain.clamp(0.0, 1.0);
        r
    }

    /// True when this region cuts audio completely rather than ducking it.
    #[must_use]
    pub fn is_cut(&self) -> bool {
        self.gain <= 0.01
    }

    /// Evaluate the smooth gain envelope (`[0.0..=1.0]`) of this region at `time_secs`.
    #[must_use]
    pub fn gain_at(&self, time_secs: f64) -> f32 {
        let s = f64::from(self.start_secs.min(self.end_secs).max(0.0));
        let e = f64::from(self.start_secs.max(self.end_secs).max(0.0));
        let span = e - s;
        if span <= 1e-4 || time_secs <= s || time_secs >= e {
            return 1.0;
        }
        let target = self.gain.clamp(0.0, 1.0);
        let fade = Self::CROSSFADE_SECS.min(span * 0.45);
        if fade <= 1e-6 {
            return target;
        }
        if time_secs < s + fade {
            let t = ((time_secs - s) / fade).clamp(0.0, 1.0);
            let w = 0.5 * (1.0 - (std::f64::consts::PI * t).cos());
            1.0 + (target - 1.0) * (w as f32)
        } else if time_secs > e - fade {
            let t = ((e - time_secs) / fade).clamp(0.0, 1.0);
            let w = 0.5 * (1.0 - (std::f64::consts::PI * t).cos());
            1.0 + (target - 1.0) * (w as f32)
        } else {
            target
        }
    }
}

/// Per-track volume, mute/solo, channel-strip DSP, sync delay, and cut/duck region settings
/// for post-save clip remixing & live WASAPI audition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemixTrackGain {
    pub label: String,
    /// Linear gain percentage (`0..=200`, where `100` = unity 0 dB, `200` = +6 dB).
    pub gain_pct: u16,
    pub muted: bool,
    pub solo: bool,
    /// Stereo balance pan (`-100` = hard Left, `0` = Center, `+100` = hard Right).
    #[serde(default)]
    pub pan: i8,
    /// Sum stereo channels to centered mono (`0.5 * (L + R)`) before panning.
    #[serde(default)]
    pub mono: bool,
    /// 2nd-order Butterworth 85 Hz High-Pass Filter (removes desk thumps & fan rumble).
    #[serde(default)]
    pub hpf_enabled: bool,
    /// Low-shelf EQ gain in dB (`-12..=12` @ 160 Hz).
    #[serde(default)]
    pub eq_low_db: i8,
    /// Vocal presence peaking EQ gain in dB (`-12..=12` @ 1.8 kHz).
    #[serde(default)]
    pub eq_mid_db: i8,
    /// High-shelf EQ gain in dB (`-12..=12` @ 7.5 kHz).
    #[serde(default)]
    pub eq_high_db: i8,
    /// Smooth noise gate (`-38 dBFS` threshold) cutting keyboard/room noise between speech.
    #[serde(default)]
    pub gate_enabled: bool,
    /// Per-track timing offset in milliseconds (`-250..=250`, negative pulls audio earlier).
    #[serde(default)]
    pub delay_ms: i16,
    /// Non-destructive per-track cut/duck time segments with smooth cosine crossfades.
    #[serde(default)]
    pub regions: Vec<RemixMuteRegion>,
}

impl RemixTrackGain {
    #[must_use]
    pub fn unity(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            gain_pct: 100,
            muted: false,
            solo: false,
            pan: 0,
            mono: false,
            hpf_enabled: false,
            eq_low_db: 0,
            eq_mid_db: 0,
            eq_high_db: 0,
            gate_enabled: false,
            delay_ms: 0,
            regions: Vec::new(),
        }
    }

    /// Effective linear amplitude factor accounting for mute and whether any track is soloed.
    #[must_use]
    pub fn effective_gain(&self, any_solo: bool) -> f32 {
        if self.muted || (any_solo && !self.solo) || self.gain_pct == 0 {
            0.0
        } else {
            f32::from(self.gain_pct.min(200)) / 100.0
        }
    }

    /// Gain in dB corresponding to `gain_pct` (`-120.0` at 0%, `0.0` at 100%, `+6.02` at 200%).
    #[must_use]
    pub fn gain_db(&self) -> f32 {
        if self.gain_pct == 0 {
            -120.0
        } else {
            20.0 * (f32::from(self.gain_pct.min(200)) / 100.0).log10()
        }
    }

    /// Stereo balance multipliers `(left, right)` with exact `(1.0, 1.0)` unity at `pan == 0`.
    #[must_use]
    pub fn pan_gains(&self) -> (f32, f32) {
        let p = (f32::from(self.pan.clamp(-100, 100))) / 100.0;
        if p.abs() < 1e-4 {
            (1.0, 1.0)
        } else if p > 0.0 {
            (((1.0 - p) * std::f32::consts::FRAC_PI_2).sin(), 1.0)
        } else {
            (1.0, ((1.0 + p) * std::f32::consts::FRAC_PI_2).sin())
        }
    }

    /// Combined cut/duck region gain multiplier at `time_secs`.
    #[must_use]
    pub fn region_gain_at(&self, time_secs: f64) -> f32 {
        let mut mul = 1.0_f32;
        for r in &self.regions {
            mul = mul.min(r.gain_at(time_secs));
        }
        mul
    }

    /// True if any channel-strip DSP effect (pan, mono, HPF, EQ, gate, or delay) is non-default.
    #[must_use]
    pub fn has_fx(&self) -> bool {
        self.pan != 0
            || self.mono
            || self.hpf_enabled
            || self.eq_low_db != 0
            || self.eq_mid_db != 0
            || self.eq_high_db != 0
            || self.gate_enabled
            || self.delay_ms != 0
    }

    /// True if any parameter on this track differs from flat unity passthrough.
    #[must_use]
    pub fn has_edits(&self) -> bool {
        self.gain_pct != 100 || self.muted || self.solo || self.has_fx() || !self.regions.is_empty()
    }

    /// Reset channel-strip FX back to neutral while preserving gain, mute, solo, and regions.
    pub fn reset_fx(&mut self) {
        self.pan = 0;
        self.mono = false;
        self.hpf_enabled = false;
        self.eq_low_db = 0;
        self.eq_mid_db = 0;
        self.eq_high_db = 0;
        self.gate_enabled = false;
        self.delay_ms = 0;
    }

    /// Reset all track controls, FX, and cut/duck regions to neutral unity.
    pub fn reset_all(&mut self) {
        self.gain_pct = 100;
        self.muted = false;
        self.solo = false;
        self.reset_fx();
        self.regions.clear();
    }
}

const fn default_remix_duck_db() -> u8 {
    9
}

const fn default_one_f32() -> f32 {
    1.0
}

/// Output loudness / peak auto-normalization target for the Master Remix Bus.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum RemixNormalizeMode {
    #[default]
    Off,
    /// Scale master mix so loudest peak lands cleanly at `-1.0 dBFS`.
    PeakMinus1Db,
    /// Scale master mix toward `-14 LUFS` calibrated active RMS loudness for YouTube/Discord.
    LoudnessMinus14,
}

/// Master bus processing controls shared between live audition and MP4 / WAV / Discord export.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemixMasterSettings {
    /// Master trim gain in tenths of dB (`-120..=60` = `-12.0 dB .. +6.0 dB`).
    #[serde(default)]
    pub gain_db_tenths: i16,
    /// Raised-cosine fade-in duration in tenths of a second (`0..=50` = `0.0s .. 5.0s`).
    #[serde(default)]
    pub fade_in_tenths: u16,
    /// Raised-cosine fade-out duration in tenths of a second (`0..=50` = `0.0s .. 5.0s`).
    #[serde(default)]
    pub fade_out_tenths: u16,
    /// Automatically duck Game, Music, and Browsers whenever Microphone or VoiceChat speaks.
    #[serde(default)]
    pub auto_duck_enabled: bool,
    /// Attenuation depth applied by sidechain auto-ducking (`3..=18` dB, default `9`).
    #[serde(default = "default_remix_duck_db")]
    pub auto_duck_db: u8,
    /// Master loudness/peak auto-normalization mode.
    #[serde(default)]
    pub normalize: RemixNormalizeMode,
    /// Computed linear makeup gain multiplier for `normalize` (`1.0` when `Off`).
    #[serde(default = "default_one_f32")]
    pub normalize_gain: f32,
    /// Live A/B audition bypass flag (`true` plays original `MasterMix`; ignored during export).
    #[serde(default)]
    pub bypass_original: bool,
}

impl Default for RemixMasterSettings {
    fn default() -> Self {
        Self {
            gain_db_tenths: 0,
            fade_in_tenths: 0,
            fade_out_tenths: 0,
            auto_duck_enabled: false,
            auto_duck_db: default_remix_duck_db(),
            normalize: RemixNormalizeMode::Off,
            normalize_gain: 1.0,
            bypass_original: false,
        }
    }
}

impl RemixMasterSettings {
    #[must_use]
    pub fn gain_db(&self) -> f32 {
        f32::from(self.gain_db_tenths.clamp(-120, 60)) / 10.0
    }

    #[must_use]
    pub fn gain_linear(&self) -> f32 {
        let db = self.gain_db();
        if db.abs() < 1e-4 {
            1.0
        } else {
            10.0_f32.powf(db / 20.0)
        }
    }

    #[must_use]
    pub fn fade_in_secs(&self) -> f64 {
        f64::from(self.fade_in_tenths.min(50)) / 10.0
    }

    #[must_use]
    pub fn fade_out_secs(&self) -> f64 {
        f64::from(self.fade_out_tenths.min(50)) / 10.0
    }

    /// Effective makeup gain combining master trim and active auto-normalization multiplier.
    #[must_use]
    pub fn effective_master_gain(&self) -> f32 {
        let norm = if self.normalize == RemixNormalizeMode::Off {
            1.0
        } else {
            self.normalize_gain.clamp(0.25, 4.0)
        };
        self.gain_linear() * norm
    }

    /// Smooth raised-cosine master fade-in / fade-out multiplier at `rel_time_secs` within `span_secs`.
    #[must_use]
    pub fn fade_multiplier(&self, rel_time_secs: f64, span_secs: f64) -> f32 {
        if span_secs <= 1e-4 {
            return 1.0;
        }
        let mut fi = self.fade_in_secs();
        let mut fo = self.fade_out_secs();
        if fi + fo > span_secs {
            let scale = span_secs / (fi + fo);
            fi *= scale;
            fo *= scale;
        }
        let mut mul = 1.0_f32;
        if fi > 1e-4 && rel_time_secs < fi {
            let t = (rel_time_secs / fi).clamp(0.0, 1.0);
            mul *= (0.5 * (1.0 - (std::f64::consts::PI * t).cos())) as f32;
        }
        if fo > 1e-4 && rel_time_secs > span_secs - fo {
            let t = ((span_secs - rel_time_secs) / fo).clamp(0.0, 1.0);
            mul *= (0.5 * (1.0 - (std::f64::consts::PI * t).cos())) as f32;
        }
        mul
    }

    #[must_use]
    pub fn has_edits(&self) -> bool {
        self.gain_db_tenths != 0
            || self.fade_in_tenths != 0
            || self.fade_out_tenths != 0
            || self.auto_duck_enabled
            || self.normalize != RemixNormalizeMode::Off
    }
}

/// Complete live/export multi-track remix state (per-track channel strips + master bus).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RemixMixConfig {
    pub tracks: Vec<RemixTrackGain>,
    #[serde(default)]
    pub master: RemixMasterSettings,
}

impl RemixMixConfig {
    /// True when any track or master control deviates from flat unity passthrough.
    #[must_use]
    pub fn has_custom_edits(&self) -> bool {
        self.tracks.iter().any(RemixTrackGain::has_edits) || self.master.has_edits()
    }

    /// Deterministic FNV-1a fingerprint for cache keys (e.g. Discord share with active remix).
    #[must_use]
    pub fn cache_fingerprint(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
        };
        for t in &self.tracks {
            mix(t.label.as_bytes());
            mix(&t.gain_pct.to_le_bytes());
            mix(&[
                u8::from(t.muted),
                u8::from(t.solo),
                t.pan as u8,
                u8::from(t.mono),
                u8::from(t.hpf_enabled),
                t.eq_low_db as u8,
                t.eq_mid_db as u8,
                t.eq_high_db as u8,
                u8::from(t.gate_enabled),
            ]);
            mix(&t.delay_ms.to_le_bytes());
            for r in &t.regions {
                mix(&r.start_secs.to_bits().to_le_bytes());
                mix(&r.end_secs.to_bits().to_le_bytes());
                mix(&r.gain.to_bits().to_le_bytes());
            }
        }
        mix(&self.master.gain_db_tenths.to_le_bytes());
        mix(&self.master.fade_in_tenths.to_le_bytes());
        mix(&self.master.fade_out_tenths.to_le_bytes());
        mix(&[
            u8::from(self.master.auto_duck_enabled),
            self.master.auto_duck_db,
            match self.master.normalize {
                RemixNormalizeMode::Off => 0,
                RemixNormalizeMode::PeakMinus1Db => 1,
                RemixNormalizeMode::LoudnessMinus14 => 2,
            },
        ]);
        mix(&self.master.normalize_gain.to_bits().to_le_bytes());
        h
    }
}

/// Pre-scanned peak & RMS amplitude waveform envelope for a single isolated audio track.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrackWaveformData {
    pub label: String,
    /// Peak linear amplitude `[0.0..=1.0]` per timeline bucket.
    pub peaks: Vec<f32>,
    /// RMS linear amplitude `[0.0..=1.0]` per timeline bucket.
    pub rms: Vec<f32>,
    /// Maximum peak level across the whole clip in dBFS (`-120.0` when silent).
    pub peak_db: f32,
    /// Average RMS level across the whole clip in dBFS (`-120.0` when silent).
    pub rms_db: f32,
    /// True when the entire track carries no audible signal (`peak_db < -65.0`).
    pub is_silent: bool,
    pub duration_secs: f64,
}

/// Multi-track waveform scan result for a saved clip opened in the Audio Mixer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClipAudioWaveforms {
    pub duration_secs: f64,
    pub tracks: Vec<TrackWaveformData>,
}

/// Real-time post-fader peak & RMS metering for one isolated track during live playback.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackMeterLevel {
    pub label: String,
    pub peak_db: f32,
    pub rms_db: f32,
}

/// Live multi-track & master bus VU metering snapshot produced by the audio playback thread.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveMixMeterSnapshot {
    pub tracks: Vec<TrackMeterLevel>,
    pub master_left_db: f32,
    pub master_right_db: f32,
    /// Soft-limiter gain reduction in dB (`<= 0.0`, `0.0` when idle).
    pub limiter_gr_db: f32,
    /// Sidechain auto-ducking attenuation currently applied in dB (`<= 0.0`, `0.0` when idle).
    pub duck_atten_db: f32,
    /// True while background live-mix stems are still initializing.
    pub loading: bool,
}

impl Default for LiveMixMeterSnapshot {
    fn default() -> Self {
        Self {
            tracks: Vec::new(),
            master_left_db: -120.0,
            master_right_db: -120.0,
            limiter_gr_db: 0.0,
            duck_atten_db: 0.0,
            loading: false,
        }
    }
}

/// Compute a safe, deterministic master normalization gain multiplier (`[0.25..=4.0]`) from
/// pre-scanned per-track waveform envelopes and the active [`RemixMixConfig`].
#[must_use]
pub fn compute_remix_normalize_gain(
    waveforms: &ClipAudioWaveforms,
    config: &RemixMixConfig,
) -> f32 {
    if config.master.normalize == RemixNormalizeMode::Off || waveforms.tracks.is_empty() {
        return 1.0;
    }
    let max_bins = waveforms
        .tracks
        .iter()
        .map(|t| t.peaks.len())
        .max()
        .unwrap_or(0);
    if max_bins == 0 {
        return 1.0;
    }
    let dur = waveforms.duration_secs.max(0.1);
    let any_solo = config.tracks.iter().any(|t| !t.muted && t.solo);
    let master_trim = config.master.gain_linear();

    let mut max_peak = 0.0_f32;
    let mut active_rms_sq_sum = 0.0_f64;
    let mut active_bins = 0_usize;

    for bin in 0..max_bins {
        let t_secs = ((bin as f64 + 0.5) / max_bins as f64) * dur;
        let fade = config.master.fade_multiplier(t_secs, dur);
        let mut bin_peak = 0.0_f32;
        let mut bin_rms_sq = 0.0_f64;

        for wf in &waveforms.tracks {
            let Some(gain) = config
                .tracks
                .iter()
                .find(|g| g.label.eq_ignore_ascii_case(&wf.label))
            else {
                continue;
            };
            let eff = gain.effective_gain(any_solo);
            if eff <= 0.0 {
                continue;
            }
            let reg = gain.region_gain_at(t_secs);
            let scale = eff * reg * fade * master_trim;
            if scale <= 0.0 {
                continue;
            }
            let pk = wf.peaks.get(bin).copied().unwrap_or(0.0) * scale;
            let rm = wf.rms.get(bin).copied().unwrap_or(0.0) * scale;
            bin_peak += pk;
            bin_rms_sq += f64::from(rm) * f64::from(rm);
        }
        max_peak = max_peak.max(bin_peak);
        let bin_rms = bin_rms_sq.sqrt();
        if bin_rms > 0.003 {
            active_rms_sq_sum += bin_rms_sq;
            active_bins += 1;
        }
    }

    match config.master.normalize {
        RemixNormalizeMode::Off => 1.0,
        RemixNormalizeMode::PeakMinus1Db => {
            if max_peak > 1e-4 {
                (0.891_25 / max_peak).clamp(0.25, 4.0)
            } else {
                1.0
            }
        }
        RemixNormalizeMode::LoudnessMinus14 => {
            if active_bins > 0 {
                let active_rms = (active_rms_sq_sum / active_bins as f64).sqrt() as f32;
                if active_rms > 1e-4 {
                    // -15.0 dBFS active stereo RMS maps cleanly to ~-14 LUFS for gaming clips.
                    (0.178 / active_rms).clamp(0.25, 4.0)
                } else {
                    1.0
                }
            } else {
                1.0
            }
        }
    }
}

/// Parameters for exporting a remixed copy (`<stem>_remix.mp4` or `.wav`) with lossless video copy.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipRemixRequest {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub tracks: Vec<RemixTrackGain>,
    pub uncategorized_loss_acknowledged: bool,
    pub bitrate_kbps: u32,
    /// Optional master bus processing (gain, fades, auto-duck, normalization).
    #[serde(default)]
    pub master: RemixMasterSettings,
    /// Optional trim range `(start_secs, end_secs)` when exporting a trimmed + remixed clip.
    #[serde(default)]
    pub range_secs: Option<(f64, f64)>,
}

/// Result summary returned after a successful lossless-video post-save remix export.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipRemixSummary {
    pub output_path: PathBuf,
    pub bytes_written: u64,
    pub duration_secs: f64,
    pub audio_tracks_written: usize,
    pub silent_export: bool,
    pub mixed_sources: Vec<String>,
    pub elapsed_ms: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_id(pid: u32, ppid: Option<u32>, exe: &str, created: u64) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            creation_time_100ns: created,
            exe_name: exe.to_string(),
            exe_path: Some(format!("C:\\Apps\\{exe}")),
            parent_pid: ppid,
        }
    }

    fn active_session(proc: ProcessIdentity) -> AudioSessionRecord {
        AudioSessionRecord {
            endpoint_id: "{ep-default}".to_string(),
            endpoint_name: "Default Headset".to_string(),
            process: proc,
            state: AudioSessionState::Active,
            is_system_sounds: false,
            is_uwp_host: false,
        }
    }

    fn all_app_enabled() -> BTreeSet<AudioTrackCategory> {
        AudioTrackCategory::ISOLATED_APP_CATEGORIES
            .into_iter()
            .collect()
    }

    #[test]
    fn precedence_override_beats_active_game_beats_allowlist() {
        let mut policy = CategoryPolicy::default();
        let discord = proc_id(100, None, "Discord.exe", 10);
        let custom_app = proc_id(200, None, "custom_game.exe", 20);
        let spotify = proc_id(300, None, "Spotify.exe", 30);

        // Mark Discord as active game AND override it to Music -> user override must win.
        policy.active_game_process = Some(discord.key());
        policy.set_override(
            "C:\\Program Files\\Discord\\Discord.exe",
            AudioTrackCategory::Music,
        );
        assert_eq!(
            policy.classify_single(&discord),
            Some(AudioTrackCategory::Music)
        );

        // Explicit per-PID override beats executable override.
        policy.set_pid_override(discord.pid, AudioTrackCategory::Browsers);
        assert_eq!(
            policy.classify_single(&discord),
            Some(AudioTrackCategory::Browsers)
        );
        policy.pid_overrides.clear();

        // Active game process beats uncategorized default.
        policy.active_game_process = Some(custom_app.key());
        assert_eq!(
            policy.classify_single(&custom_app),
            Some(AudioTrackCategory::Game)
        );

        // Built-in allowlist classifies Spotify as Music.
        assert_eq!(
            policy.classify_single(&spotify),
            Some(AudioTrackCategory::Music)
        );
    }

    #[test]
    fn pid_reuse_defeated_by_creation_time_check() {
        // Exited browser launcher had PID 50; a younger unrelated app reused PID 50 (created=500)
        // after an older unknown app (PID 60, parent_pid=50, created=100) started.
        let recycled_browser = proc_id(50, None, "chrome.exe", 500);
        let unrelated_child = proc_id(60, Some(50), "mystery_tool.exe", 100);
        assert!(!is_valid_direct_parent(&recycled_browser, &unrelated_child));

        let plan = resolve_category_plan(
            &[recycled_browser, unrelated_child.clone()],
            &[active_session(unrelated_child)],
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        assert!(!plan.targets.contains_key(&AudioTrackCategory::Browsers));
        assert!(plan.uncategorized_in_desktop);
        assert_eq!(plan.uncategorized_processes, vec!["mystery_tool.exe"]);
    }

    #[test]
    fn parent_and_child_deduplicated_without_double_capture() {
        let chrome_parent = proc_id(12, None, "chrome.exe", 100);
        let chrome_child = proc_id(13, Some(12), "chrome.exe", 120);
        let plan = resolve_category_plan(
            &[chrome_parent.clone(), chrome_child.clone()],
            &[active_session(chrome_parent), active_session(chrome_child)],
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        let web = plan
            .targets
            .get(&AudioTrackCategory::Browsers)
            .expect("Browsers target");
        assert_eq!(web.root_pids, vec![12]);
        assert_eq!(web.confidence, SourceConfidence::IsolatedVerified);
    }

    #[test]
    fn depth1_cap_never_targets_grandparent_launcher() {
        // Depth 0: launcher (10) -> Depth 1: browser parent (20) -> Depth 2: audio utility (30).
        // Even if launcher were matched, Windows depth-1 limit requires targeting PID 30 (or 20),
        // never grandparent PID 10.
        let launcher = proc_id(10, None, "chrome_launcher.exe", 10);
        let parent = proc_id(20, Some(10), "chrome.exe", 20);
        let child = proc_id(30, Some(20), "audio_worker.exe", 30);

        let plan = resolve_category_plan(
            &[launcher, parent, child.clone()],
            &[active_session(child)],
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        let web = plan
            .targets
            .get(&AudioTrackCategory::Browsers)
            .expect("Browsers classified via ancestor");
        assert_eq!(web.root_pids, vec![30]);
        assert!(!web.root_pids.contains(&10));
    }

    #[test]
    fn sibling_workers_collapse_to_pure_parent_only_when_no_cross_category_leak() {
        // Case A: Two browser audio workers under `chrome.exe` -> collapses to single parent PID 20.
        let chrome_parent = proc_id(20, None, "chrome.exe", 100);
        let worker_a = proc_id(21, Some(20), "chrome.exe", 110);
        let worker_b = proc_id(22, Some(20), "chrome.exe", 115);
        let plan_pure = resolve_category_plan(
            &[chrome_parent, worker_a.clone(), worker_b.clone()],
            &[active_session(worker_a), active_session(worker_b)],
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        assert_eq!(
            plan_pure.targets[&AudioTrackCategory::Browsers].root_pids,
            vec![20]
        );

        // Case B: Parent (50) spawns both a Browser child (51) and an overridden Music child (52).
        // Lifting to parent 50 would leak Music into Browsers -> must keep child PIDs separate!
        let mut policy = CategoryPolicy::default();
        policy.set_override("music_child.exe", AudioTrackCategory::Music);
        let shared_parent = proc_id(50, None, "chrome.exe", 100);
        let web_child = proc_id(51, Some(50), "chrome.exe", 110);
        let music_child = proc_id(52, Some(50), "music_child.exe", 115);
        let plan_mixed = resolve_category_plan(
            &[shared_parent, web_child.clone(), music_child.clone()],
            &[active_session(web_child), active_session(music_child)],
            &policy,
            &all_app_enabled(),
        );
        assert_eq!(
            plan_mixed.targets[&AudioTrackCategory::Browsers].root_pids,
            vec![51]
        );
        assert_eq!(
            plan_mixed.targets[&AudioTrackCategory::Music].root_pids,
            vec![52]
        );
    }

    #[test]
    fn multiple_unrelated_apps_in_one_category_mark_multi_process_grouped() {
        let chrome = proc_id(101, None, "chrome.exe", 10);
        let firefox = proc_id(202, None, "firefox.exe", 20);
        let plan = resolve_category_plan(
            &[chrome.clone(), firefox.clone()],
            &[active_session(chrome), active_session(firefox)],
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        let web = &plan.targets[&AudioTrackCategory::Browsers];
        assert_eq!(web.root_pids, vec![101, 202]);
        assert_eq!(
            web.confidence,
            SourceConfidence::MultiProcessGrouped {
                root_pids: vec![101, 202]
            }
        );
    }

    #[test]
    fn zero_cost_when_category_disabled_or_session_inactive() {
        let game = proc_id(10, None, "VALORANT-Win64-Shipping.exe", 10);
        let mut inactive_chat = active_session(proc_id(20, None, "Discord.exe", 20));
        inactive_chat.state = AudioSessionState::Inactive;

        let mut only_voice = BTreeSet::new();
        only_voice.insert(AudioTrackCategory::VoiceChat);

        let plan = resolve_category_plan(
            &[game.clone(), inactive_chat.process.clone()],
            &[active_session(game), inactive_chat],
            &CategoryPolicy::default(),
            &only_voice,
        );
        assert!(plan.targets.is_empty());
    }

    #[test]
    fn shared_process_ambiguity_and_self_exclusion() {
        let mut policy = CategoryPolicy {
            self_pid: Some(999),
            ..CategoryPolicy::default()
        };
        policy.shared_process_hints.insert(
            "chrome.exe".to_string(),
            "Browser tab may carry Spotify or Discord Web".to_string(),
        );

        let val = proc_id(10, None, "VALORANT-Win64-Shipping.exe", 10);
        let chrome = proc_id(20, None, "chrome.exe", 20);
        let wisp_self = proc_id(999, None, "wisp.exe", 5);
        let wisp_child = proc_id(1000, Some(999), "wisp.exe", 15);

        let plan = resolve_category_plan(
            &[
                val.clone(),
                chrome.clone(),
                wisp_self.clone(),
                wisp_child.clone(),
            ],
            &[
                active_session(val),
                active_session(chrome),
                active_session(wisp_self),
                active_session(wisp_child),
            ],
            &policy,
            &all_app_enabled(),
        );

        assert_eq!(plan.self_excluded_pids, vec![999, 1000]);
        assert!(matches!(
            plan.targets[&AudioTrackCategory::Game].confidence,
            SourceConfidence::SharedProcessAmbiguous { .. }
        ));
        assert!(matches!(
            plan.targets[&AudioTrackCategory::Browsers].confidence,
            SourceConfidence::SharedProcessAmbiguous { .. }
        ));
    }

    #[test]
    fn selective_remix_rejects_aggregates_and_requires_uncategorized_disclosure() {
        let manifest = CaptureManifest {
            uncategorized_in_desktop: true,
            uncategorized_processes: vec!["soundboard.exe".to_string()],
            ..CaptureManifest::default()
        };

        let err_agg = validate_selective_remix_plan(
            &SelectiveRemixRequest {
                selected_sources: vec![
                    AudioTrackCategory::DesktopAll,
                    AudioTrackCategory::Microphone,
                ],
                uncategorized_loss_acknowledged: true,
            },
            &manifest,
        )
        .unwrap_err();
        assert_eq!(
            err_agg,
            RemixPlanError::AggregateTrackForbidden {
                category: AudioTrackCategory::DesktopAll
            }
        );

        let err_disc = validate_selective_remix_plan(
            &SelectiveRemixRequest {
                selected_sources: vec![
                    AudioTrackCategory::Game,
                    AudioTrackCategory::Browsers,
                    AudioTrackCategory::Microphone,
                ],
                uncategorized_loss_acknowledged: false,
            },
            &manifest,
        )
        .unwrap_err();
        assert_eq!(
            err_disc,
            RemixPlanError::UncategorizedLossDisclosureRequired {
                uncategorized_processes: vec!["soundboard.exe".to_string()]
            }
        );

        let ok = validate_selective_remix_plan(
            &SelectiveRemixRequest {
                selected_sources: vec![
                    AudioTrackCategory::Game,
                    AudioTrackCategory::Browsers,
                    AudioTrackCategory::Microphone,
                ],
                uncategorized_loss_acknowledged: true,
            },
            &manifest,
        )
        .expect("acknowledged selective remix succeeds");
        assert!(ok.uncategorized_excluded);
        assert_eq!(
            ok.validated_stems,
            vec![
                AudioTrackCategory::Game,
                AudioTrackCategory::Browsers,
                AudioTrackCategory::Microphone,
            ]
        );
    }

    #[test]
    fn riot_client_executables_classify_as_game_without_uncategorized_warning() {
        let valorant = proc_id(1001, None, "VALORANT-Win64-Shipping.exe", 10_000);
        let riot_client = proc_id(1002, None, "Riot Client.exe", 9_000);
        let riot_services = proc_id(1003, None, "RiotClientServices.exe", 8_000);
        let procs = vec![valorant.clone(), riot_client.clone(), riot_services.clone()];
        let sessions = vec![
            active_session(valorant),
            active_session(riot_client),
            active_session(riot_services),
        ];
        let plan = resolve_category_plan(
            &procs,
            &sessions,
            &CategoryPolicy::default(),
            &all_app_enabled(),
        );
        assert!(
            !plan.uncategorized_in_desktop,
            "Riot Client helpers should classify as Game, not uncategorized: {:?}",
            plan.uncategorized_processes
        );
        assert!(plan.uncategorized_processes.is_empty());
        let game = plan
            .targets
            .get(&AudioTrackCategory::Game)
            .expect("Game category resolved");
        assert!(game.root_pids.contains(&1001));
        assert!(game.root_pids.contains(&1002));
        assert!(game.root_pids.contains(&1003));
    }

    #[test]
    fn remix_mute_region_applies_smooth_crossfade_envelope() {
        let cut = RemixMuteRegion::mute(2.0, 4.0);
        assert!(cut.is_cut());
        assert_eq!(cut.gain_at(1.5), 1.0);
        assert_eq!(cut.gain_at(4.5), 1.0);
        assert!(cut.gain_at(3.0).abs() < 1e-6);
        let mid_ramp_in = cut.gain_at(2.0 + RemixMuteRegion::CROSSFADE_SECS * 0.5);
        assert!(
            (mid_ramp_in - 0.5).abs() < 0.02,
            "cosine midpoint should be ~0.5, got {mid_ramp_in}"
        );
        let mid_ramp_out = cut.gain_at(4.0 - RemixMuteRegion::CROSSFADE_SECS * 0.5);
        assert!((mid_ramp_out - 0.5).abs() < 0.02);

        let duck = RemixMuteRegion::duck(1.0, 2.0, 0.25);
        assert!(!duck.is_cut());
        assert!((duck.gain_at(1.5) - 0.25).abs() < 1e-5);
    }

    #[test]
    fn remix_pan_master_fades_normalize_and_fingerprint_behave_accurately() {
        let mut t = RemixTrackGain::unity("Game");
        assert_eq!(t.pan_gains(), (1.0, 1.0));
        t.pan = -100;
        let (ll, lr) = t.pan_gains();
        assert!((ll - 1.0).abs() < 1e-5 && lr.abs() < 1e-5);
        t.pan = 100;
        let (rl, rr) = t.pan_gains();
        assert!(rl.abs() < 1e-5 && (rr - 1.0).abs() < 1e-5);

        let master = RemixMasterSettings {
            fade_in_tenths: 10,  // 1.0 s
            fade_out_tenths: 10, // 1.0 s
            ..RemixMasterSettings::default()
        };
        assert!(master.fade_multiplier(0.0, 10.0) < 0.01);
        assert!((master.fade_multiplier(0.5, 10.0) - 0.5).abs() < 0.02);
        assert!((master.fade_multiplier(5.0, 10.0) - 1.0).abs() < 1e-5);
        assert!(master.fade_multiplier(10.0, 10.0) < 0.01);

        let wf = ClipAudioWaveforms {
            duration_secs: 4.0,
            tracks: vec![TrackWaveformData {
                label: "Game".into(),
                peaks: vec![0.25; 64],
                rms: vec![0.10; 64],
                peak_db: -12.0,
                rms_db: -20.0,
                is_silent: false,
                duration_secs: 4.0,
            }],
        };
        let mut cfg = RemixMixConfig {
            tracks: vec![RemixTrackGain::unity("Game")],
            master: RemixMasterSettings {
                normalize: RemixNormalizeMode::PeakMinus1Db,
                ..RemixMasterSettings::default()
            },
        };
        let fp1 = cfg.cache_fingerprint();
        let gain_pk = compute_remix_normalize_gain(&wf, &cfg);
        assert!((gain_pk - (0.891_25 / 0.25)).abs() < 0.05);

        cfg.master.normalize = RemixNormalizeMode::LoudnessMinus14;
        let gain_lufs = compute_remix_normalize_gain(&wf, &cfg);
        assert!((gain_lufs - 1.78).abs() < 0.05);
        assert_ne!(fp1, cfg.cache_fingerprint());
    }
}
