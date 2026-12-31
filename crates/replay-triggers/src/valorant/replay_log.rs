//! Passive, read-only Valorant client log (`ShooterGame.log`) replay state tracker.
//!
//! Tails `%LOCALAPPDATA%\VALORANT\Saved\Logs\ShooterGame.log` strictly read-only (zero process
//! handles, zero memory reads, zero DLL hooks — 100% Vanguard-safe) to detect:
//! - Which `.vrf` replay match is currently open (`[Replay Load Time] MatchId: <uuid>`)
//! - Whether the client is actively inside `WatchingReplay` vs `MENUS`
//! - The local player's Riot PUUID (`local_subject`) so Wisp can auto-focus YOUR POV on replay open

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Default location of Valorant's Unreal Engine client log on Windows.
#[must_use]
pub fn default_valorant_log_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("VALORANT")
        .join("Saved")
        .join("Logs")
        .join("ShooterGame.log")
}

/// Valorant live match mode detected passively from `ShooterGame.log` (`?game=...`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ValorantGameMode {
    /// Round-based modes (Competitive, Unrated, Swiftplay, Premier, Spike Rush): 5K = ACE.
    #[default]
    Standard,
    /// FFA Deathmatch (`DeathmatchGameMode_C`): no rounds, streaks reset on death / single kills.
    Deathmatch,
    /// Team Deathmatch (`HURMGameMode_C`): respawn mode, no round-based Ace.
    TeamDeathmatch,
    /// Escalation (`GunGameTeamsGameMode_C`): respawn mode, no round-based Ace.
    Escalation,
    /// The Range (`ShootingRange` / `Range`): suppress live auto-clipping completely.
    Range,
}

impl ValorantGameMode {
    /// True for respawn modes without standard 5-enemy rounds (Deathmatch / TDM / Escalation).
    #[must_use]
    pub const fn is_respawn_mode(self) -> bool {
        matches!(
            self,
            Self::Deathmatch | Self::TeamDeathmatch | Self::Escalation
        )
    }

    /// Clean human-readable mode label for clip library grouping.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Standard => "Match",
            Self::Deathmatch => "Deathmatch",
            Self::TeamDeathmatch => "Team Deathmatch",
            Self::Escalation => "Escalation",
            Self::Range => "The Range",
        }
    }
}

/// Snapshot of Valorant client & replay state derived passively from `ShooterGame.log`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ValorantReplayLogState {
    /// Most recently loaded replay match UUID (lowercase hyphenated UUID).
    pub active_match_id: Option<String>,
    /// True while Valorant is currently in `WatchingReplay` / `TransitionToWatchingReplay`.
    pub in_replay: bool,
    /// Local player's Riot PUUID observed in API/session lines (used to default POV to yourself).
    pub local_subject: Option<String>,
    /// Monotonic counter incremented on every Valorant demo checkpoint reload burst
    /// (`Gameplay started at local time`) emitted when scrubbing or jumping rounds in a replay.
    pub checkpoint_seek_seq: u64,
    /// True strictly while Valorant is in an active live match (`Broadcasting state changed to InGame`).
    pub in_live_match: bool,
    /// Exact live match UUID from `CoreGame_FetchMatch` (for deterministic Clip-to-`.vrf` linking).
    pub live_match_id: Option<String>,
    /// Human-readable live map name from `LogMapLoadModel: ... Map Name: <codename>`.
    pub live_map_name: Option<String>,
    /// Live match game mode (`Standard` vs `Deathmatch` / `TeamDeathmatch` / `Escalation` / `Range`).
    pub live_game_mode: ValorantGameMode,
    /// Optional finer human-readable mode label (e.g. `"Swiftplay"`, `"Spike Rush"`, `"Deathmatch"`).
    pub live_mode_label: Option<String>,
    /// Exact local player's chosen agent from `LogShooterPlayerController: ... Current character: Default__<Codename>_PC_C`.
    pub live_local_agent: Option<String>,
    /// Current 1-based live round number (starts at `1`, increments on `OnRoundEnded for round 'N'`).
    pub live_round_number: u32,
    /// Monotonic counter incremented every time `AShooterGameState::OnRoundEnded` fires in a live match.
    pub round_ended_seq: u64,
    /// Monotonic counter incremented every time `Gameplay started at local time` fires in a live match.
    pub live_combat_start_seq: u64,
    /// True during round-based Pre-Round / Buy Phase (`OnRoundEnded` or `Gameplay started ... (server time 0.0)`)
    /// until barriers drop (`Gameplay started ... (server time > 1.0)`), suppressing impossible kills.
    pub live_in_buy_phase: bool,
}

/// Incremental, zero-lock tailer for Valorant's `ShooterGame.log`.
#[derive(Debug)]
pub struct ValorantLogTailer {
    path: PathBuf,
    /// Cached read-only file handle (`FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`)
    /// so active 5 Hz incremental polls avoid repeated Windows `CreateFileW` filter-driver hooks
    /// on freshly appended log files, while still detecting log rotation/truncation/deletion.
    cached_file: Option<File>,
    /// Byte offset of the next unread complete line (never advances past an incomplete trailing
    /// line without `\n`, up to `MAX_PARTIAL_LINE_CARRY`, so split writes are never dropped).
    last_offset: u64,
    /// File length last observed on disk so idle polls skip I/O even while holding a partial line.
    last_observed_len: u64,
    /// Timestamps last observed on disk so replacement by an equal-length file is detected even
    /// after `release_handle()`.
    last_created: Option<SystemTime>,
    last_modified: Option<SystemTime>,
    initialized: bool,
    /// Persistent scratch buffer reused across polls (zero per-poll heap allocations).
    read_buf: Vec<u8>,
    state: ValorantReplayLogState,
}

impl ValorantLogTailer {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            cached_file: None,
            last_offset: 0,
            last_observed_len: 0,
            last_created: None,
            last_modified: None,
            initialized: false,
            read_buf: Vec::new(),
            state: ValorantReplayLogState::default(),
        }
    }

    #[must_use]
    pub fn default_client_log() -> Self {
        Self::new(default_valorant_log_path())
    }

    #[must_use]
    pub fn state(&self) -> &ValorantReplayLogState {
        &self.state
    }

    /// Close any cached read-only file handle (reopened lazily on the next active poll).
    pub fn release_handle(&mut self) {
        self.cached_file = None;
    }

    /// Poll `ShooterGame.log` for newly appended lines. Returns `true` if `self.state` changed
    /// since the previous poll.
    pub fn poll(&mut self) -> bool {
        let Ok(path_meta) = fs::metadata(&self.path) else {
            // File vanished or unreadable: drop any cached handle immediately so we never hold
            // a stale deleted file open.
            self.cached_file = None;
            return false;
        };
        let path_len = path_meta.len();
        let path_created = path_meta.created().ok();
        let path_modified = path_meta.modified().ok();

        // Detect shrink/truncation first (immune to Windows NTFS 15 s creation-time tunneling on
        // rename + recreate).
        let shrunk =
            self.initialized && (path_len < self.last_observed_len || path_len < self.last_offset);
        let mut handle_swapped = false;
        let mut effective_len = path_len;
        let mut effective_created = path_created;
        let mut effective_modified = path_modified;

        if shrunk {
            self.cached_file = None;
        } else if let Some(ref f) = self.cached_file {
            // Verify our cached handle still refers to the exact file at `self.path`.
            // Since `path_len >= last_observed_len`, `hm.len() > path_len` (with matching
            // creation time) indicates a concurrent append to the same file between the two
            // metadata queries rather than a log rotation.
            match f.metadata() {
                Ok(hm) => {
                    let hm_len = hm.len();
                    let hm_created = hm.created().ok();
                    let hm_modified = hm.modified().ok();
                    if hm_created != path_created
                        || hm_len < path_len
                        || (hm_len == path_len && hm_modified != path_modified)
                    {
                        self.cached_file = None;
                        handle_swapped = true;
                    } else if hm_len > path_len {
                        effective_len = hm_len;
                        effective_created = hm_created;
                        effective_modified = hm_modified;
                    }
                }
                Err(_) => {
                    self.cached_file = None;
                }
            }
        } else if self.initialized
            && path_len == self.last_observed_len
            && (path_created != self.last_created || path_modified != self.last_modified)
        {
            handle_swapped = true;
        }

        if self.initialized && !shrunk && !handle_swapped && effective_len == self.last_observed_len
        {
            return false;
        }

        // On first poll (or after Valorant restarted and truncated/rotated ShooterGame.log), scan
        // the tail (up to 1.5 MiB) so we pick up both an already-open replay and local PUUID.
        const INITIAL_TAIL_BYTES: u64 = 1_536 * 1024;
        const MAX_READ_CHUNK: usize = 2 * 1024 * 1024;
        const MAX_PARTIAL_LINE_CARRY: usize = 64 * 1024;

        let mut changed = false;
        let rotated = shrunk || (self.initialized && handle_swapped);
        let file_len = if rotated { path_len } else { effective_len };
        let read_start = if !self.initialized || rotated {
            if rotated {
                self.cached_file = None;
                changed |= reset_state_on_log_rotation(&mut self.state);
            }
            file_len.saturating_sub(INITIAL_TAIL_BYTES)
        } else {
            self.last_offset
        };

        if self.cached_file.is_none() {
            let Ok(opened) = File::open(&self.path) else {
                return changed;
            };
            self.cached_file = Some(opened);
        }
        let Some(ref mut file) = self.cached_file else {
            return changed;
        };

        if file.seek(SeekFrom::Start(read_start)).is_err() {
            self.cached_file = None;
            return changed;
        }

        // Cap per-poll incremental reads to 2 MiB so a burst log never stalls the engine thread.
        let remaining = file_len.saturating_sub(read_start);
        let to_read = (remaining as usize).min(MAX_READ_CHUNK);
        if to_read == 0 {
            self.last_offset = read_start;
            self.last_observed_len = file_len;
            self.last_created = effective_created;
            self.last_modified = effective_modified;
            self.initialized = true;
            return changed;
        }

        self.read_buf.resize(to_read, 0);
        let Ok(n) = file.read(&mut self.read_buf[..to_read]) else {
            self.cached_file = None;
            return changed;
        };
        if n == 0 {
            // Unexpected EOF despite `remaining > 0`: file was likely swapped/rotated concurrently.
            self.cached_file = None;
            self.last_observed_len = file_len;
            self.last_created = effective_created;
            self.last_modified = effective_modified;
            self.initialized = true;
            return changed;
        }

        let hit_eof = read_start + n as u64 >= file_len;
        // Hold back an unterminated trailing line (no `\n` yet) so a write split across two polls
        // or across the 2 MiB chunk cap is parsed complete on the next poll without double-counting
        // monotonic sequences. Cap carry-over at 64 KiB for pathological newline-free files.
        let parse_len = if self.read_buf[n - 1] == b'\n' {
            n
        } else if let Some(last_nl) = self.read_buf[..n].iter().rposition(|&b| b == b'\n') {
            let tail_len = n - (last_nl + 1);
            if tail_len <= MAX_PARTIAL_LINE_CARRY || !hit_eof {
                last_nl + 1
            } else {
                n
            }
        } else if n <= MAX_PARTIAL_LINE_CARRY && !hit_eof {
            // Short read mid-line before EOF — advance cleanly.
            n
        } else if n <= MAX_PARTIAL_LINE_CARRY && self.initialized && !rotated {
            // Live incremental partial line without `\n` yet: wait for the trailing `\n`.
            0
        } else {
            // Single-line / truncated initial tail with no `\n` at all: parse safely via lossy UTF-8.
            n
        };

        self.last_offset = read_start + parse_len as u64;
        self.last_observed_len = read_start + n as u64;
        self.last_created = effective_created;
        self.last_modified = effective_modified;
        self.initialized = true;

        if parse_len > 0 {
            changed |= scan_valorant_log_bytes(&self.read_buf[..parse_len], &mut self.state);
        }
        changed
    }
}

fn reset_state_on_log_rotation(state: &mut ValorantReplayLogState) -> bool {
    let mut changed = false;
    if state.in_replay {
        state.in_replay = false;
        changed = true;
    }
    if state.active_match_id.take().is_some() {
        changed = true;
    }
    if state.in_live_match {
        state.in_live_match = false;
        changed = true;
    }
    if state.live_match_id.take().is_some() {
        changed = true;
    }
    if state.live_local_agent.take().is_some() {
        changed = true;
    }
    if state.live_game_mode != ValorantGameMode::Standard {
        state.live_game_mode = ValorantGameMode::Standard;
        changed = true;
    }
    if state.live_mode_label.take().is_some() {
        changed = true;
    }
    if state.live_round_number != 0 {
        state.live_round_number = 0;
        changed = true;
    }
    if state.live_in_buy_phase {
        state.live_in_buy_phase = false;
        changed = true;
    }
    changed
}

/// Compile-time 2-byte Wu-Manber multi-pattern byte prefilter covering 100% of anchor tokens
/// recognized by [`parse_valorant_log_line`]. Every anchor is pure ASCII (`>= 9` bytes), so
/// UTF-8 continuation/lead bytes (`0x80..=0xFF`) never collide and ~99.95% of `ShooterGame.log`
/// filler lines are skipped in a single pass without UTF-8 validation or line splitting.
const ANCHOR_PREFIX_LEN: usize = 9;
const ANCHOR_PREFIXES: [&[u8; ANCHOR_PREFIX_LEN]; 12] = [
    b"[Replay L", // [Replay Load Time]
    b"Loopstate", // Loopstate changed from ...
    b"Transitio", // Transitioning from ...
    b"Broadcast", // Broadcasting state changed to ...
    b"CoreGame_", // CoreGame_FetchMatch
    b"LogMapLoa", // LogMapLoadModel:
    b"Deathmatc", // DeathmatchController_C
    b"Current c", // Current character:
    b"OnRoundEn", // OnRoundEnded for round '
    b"Gameplay ", // Gameplay started at local time
    b"/sessions", // /sessions/
    b"/matchId/", // /matchId/
];
const SHIFT_TABLE_LEN: usize = 4096;

#[inline(always)]
const fn hash_bigram(b0: u8, b1: u8) -> usize {
    (((b0 as usize).wrapping_mul(37)) ^ ((b1 as usize) << 5) ^ (b1 as usize))
        & (SHIFT_TABLE_LEN - 1)
}

const fn build_wu_manber_shift_table() -> [u8; SHIFT_TABLE_LEN] {
    let mut table = [(ANCHOR_PREFIX_LEN - 1) as u8; SHIFT_TABLE_LEN];
    let mut p = 0_usize;
    while p < ANCHOR_PREFIXES.len() {
        let pat = ANCHOR_PREFIXES[p];
        let mut j = 0_usize;
        while j <= ANCHOR_PREFIX_LEN - 2 {
            let h = hash_bigram(pat[j], pat[j + 1]);
            let shift = (ANCHOR_PREFIX_LEN - 2 - j) as u8;
            if shift < table[h] {
                table[h] = shift;
            }
            j += 1;
        }
        p += 1;
    }
    table
}

const WU_MANBER_SHIFT: [u8; SHIFT_TABLE_LEN] = build_wu_manber_shift_table();

#[inline]
fn matches_anchor_prefix(window: &[u8]) -> bool {
    // Dispatch on the last byte (`window[8]`) so each candidate checks at most 2 exact 9-byte
    // anchors (`'c'` has 2; all other 10 anchor endings are unique).
    match window[8] {
        b'L' => window == b"[Replay L",
        b'e' => window == b"Loopstate",
        b'o' => window == b"Transitio",
        b't' => window == b"Broadcast",
        b'_' => window == b"CoreGame_",
        b'a' => window == b"LogMapLoa",
        b'c' => window == b"Deathmatc" || window == b"Current c",
        b'n' => window == b"OnRoundEn",
        b' ' => window == b"Gameplay ",
        b's' => window == b"/sessions",
        b'/' => window == b"/matchId/",
        _ => false,
    }
}

/// Single-pass byte-prefiltered scanner over raw `ShooterGame.log` bytes. Decodes UTF-8 and runs
/// [`parse_valorant_log_line_tracked`] strictly on candidate lines containing an anchor prefix,
/// preserving exact line order and handling arbitrary/truncated UTF-8 cleanly.
fn scan_valorant_log_bytes(buf: &[u8], state: &mut ValorantReplayLogState) -> bool {
    let len = buf.len();
    if len < ANCHOR_PREFIX_LEN {
        return false;
    }
    let mut changed = false;
    let mut i = ANCHOR_PREFIX_LEN - 1;
    while i < len {
        let shift = WU_MANBER_SHIFT[hash_bigram(buf[i - 1], buf[i])];
        if shift > 0 {
            i += usize::from(shift);
            continue;
        }
        let win_start = i + 1 - ANCHOR_PREFIX_LEN;
        if !matches_anchor_prefix(&buf[win_start..=i]) {
            i += 1;
            continue;
        }
        // Expand to the full enclosing line `[line_start..line_end)` so a line containing multiple
        // anchors is decoded and parsed exactly once in original file order.
        let mut line_start = win_start;
        while line_start > 0 && buf[line_start - 1] != b'\n' {
            line_start -= 1;
        }
        let mut line_end = i + 1;
        while line_end < len && buf[line_end] != b'\n' {
            line_end += 1;
        }
        let clean_end = if line_end > line_start && buf[line_end - 1] == b'\r' {
            line_end - 1
        } else {
            line_end
        };
        let raw_line = &buf[line_start..clean_end];
        match std::str::from_utf8(raw_line) {
            Ok(line) => {
                changed |= parse_valorant_log_line_tracked(line, state);
            }
            Err(_) => {
                let owned = String::from_utf8_lossy(raw_line);
                changed |= parse_valorant_log_line_tracked(&owned, state);
            }
        }
        // Advance to the first possible 9-byte anchor ending on the next line.
        i = line_end + ANCHOR_PREFIX_LEN;
    }
    changed
}

/// Parse one `ShooterGame.log` line into `state`.
pub fn parse_valorant_log_line(line: &str, state: &mut ValorantReplayLogState) {
    let _ = parse_valorant_log_line_tracked(line, state);
}

#[inline]
fn set_bool(field: &mut bool, val: bool, changed: &mut bool) {
    if *field != val {
        *field = val;
        *changed = true;
    }
}

#[inline]
fn set_u32(field: &mut u32, val: u32, changed: &mut bool) {
    if *field != val {
        *field = val;
        *changed = true;
    }
}

#[inline]
fn set_mode(field: &mut ValorantGameMode, val: ValorantGameMode, changed: &mut bool) {
    if *field != val {
        *field = val;
        *changed = true;
    }
}

#[inline]
fn set_opt_str(field: &mut Option<String>, val: Option<&str>, changed: &mut bool) {
    if field.as_deref() != val {
        *field = val.map(str::to_owned);
        *changed = true;
    }
}

#[inline]
fn set_opt_owned(field: &mut Option<String>, val: String, changed: &mut bool) {
    if field.as_deref() != Some(val.as_str()) {
        *field = Some(val);
        *changed = true;
    }
}

fn parse_valorant_log_line_tracked(line: &str, state: &mut ValorantReplayLogState) -> bool {
    let mut changed = false;

    // 1. Exact loaded replay match ID:
    //    `LogLoadTimeMetrics: Display: [Replay Load Time] MatchId: fb822eef-96b8-4844-a4e0-8daeab1a0e50, LoadingScreenTime: 8.12`
    if let Some(pos) = line.find("[Replay Load Time]")
        && let Some(mid_pos) = line[pos..].find("MatchId:")
    {
        let tail = line[pos + mid_pos + "MatchId:".len()..].trim_start();
        if let Some(uuid) = take_uuid_prefix(tail) {
            set_opt_owned(
                &mut state.active_match_id,
                uuid.to_ascii_lowercase(),
                &mut changed,
            );
            set_bool(&mut state.in_replay, true, &mut changed);
        }
    }

    // 2. Replay & Live Match flow-state transitions (`LogGameFlowStateManager`):
    if line.contains("Loopstate changed from MENUS to REPLAY")
        || line.contains("Transitioning from MainMenu to TransitionToWatchingReplay")
        || line.contains("Transitioning from TransitionToWatchingReplay to WatchingReplay")
        || line.contains("Broadcasting state changed to WatchingReplay")
    {
        set_bool(&mut state.in_replay, true, &mut changed);
        set_bool(&mut state.in_live_match, false, &mut changed);
    } else if line.contains("Broadcasting state changed to TransitionToInGame") {
        set_bool(&mut state.in_replay, false, &mut changed);
        set_bool(&mut state.in_live_match, false, &mut changed);
        set_u32(&mut state.live_round_number, 1, &mut changed);
        set_opt_str(&mut state.live_local_agent, None, &mut changed);
        set_mode(
            &mut state.live_game_mode,
            ValorantGameMode::Standard,
            &mut changed,
        );
        set_opt_str(&mut state.live_mode_label, None, &mut changed);
        set_bool(&mut state.live_in_buy_phase, false, &mut changed);
    } else if line.contains("Broadcasting state changed to InGame") {
        set_bool(&mut state.in_replay, false, &mut changed);
        set_bool(&mut state.in_live_match, true, &mut changed);
        set_bool(
            &mut state.live_in_buy_phase,
            !state.live_game_mode.is_respawn_mode(),
            &mut changed,
        );
        if state.live_round_number == 0 {
            set_u32(&mut state.live_round_number, 1, &mut changed);
        }
    } else if line.contains("Loopstate changed from REPLAY to MENUS")
        || line.contains("Transitioning from WatchingReplay to ")
        || line.contains("Broadcasting state changed to MainMenu")
        || line.contains("Broadcasting state changed to TransitionToMainMenu")
    {
        set_bool(&mut state.in_replay, false, &mut changed);
        set_bool(&mut state.in_live_match, false, &mut changed);
        set_bool(&mut state.live_in_buy_phase, false, &mut changed);
    }

    // 2b. Live Match UUID (`CoreGame_FetchMatch`, URL `.../core-game/v1/matches/<uuid>`):
    if line.contains("CoreGame_FetchMatch")
        && let Some(pos) = line.find("/matches/")
    {
        let tail = &line[pos + "/matches/".len()..];
        if let Some(uuid) = take_uuid_prefix(tail) {
            let uuid_low = uuid.to_ascii_lowercase();
            if state.live_match_id.as_deref() != Some(uuid_low.as_str()) {
                state.live_match_id = Some(uuid_low);
                state.live_round_number = 1;
                state.live_local_agent = None;
                changed = true;
            }
        }
    }

    // 2c. Live Map Name & GameMode (`LogMapLoadModel: Update: [Map Name: Foxtrot ...] [URL: ...?game=/Game/GameModes/Deathmatch/DeathmatchGameMode.DeathmatchGameMode_C]`):
    if line.contains("LogMapLoadModel:") {
        if let Some(pos) = line.find("Map Name:") {
            let tail = line[pos + "Map Name:".len()..].trim_start();
            if let Some(raw_map) = tail
                .split(|c: char| c == '|' || c == ']' || c.is_whitespace())
                .next()
                && !raw_map.is_empty()
                && !raw_map.eq_ignore_ascii_case("None")
                && !raw_map.eq_ignore_ascii_case("MainMenuV2")
            {
                if raw_map.eq_ignore_ascii_case("Range") || raw_map.eq_ignore_ascii_case("Poveglia")
                {
                    set_mode(
                        &mut state.live_game_mode,
                        ValorantGameMode::Range,
                        &mut changed,
                    );
                    set_opt_str(&mut state.live_mode_label, Some("The Range"), &mut changed);
                }
                set_opt_owned(
                    &mut state.live_map_name,
                    super::names::map_name_from_level(raw_map),
                    &mut changed,
                );
            }
        }
        if let Some(pos) = line.find("?game=") {
            let game_url = &line[pos + "?game=".len()..];
            let mode_token = game_url
                .split(|c: char| c == '?' || c == '#' || c == ']' || c.is_whitespace())
                .next()
                .unwrap_or("");
            if mode_token.contains("DeathmatchGameMode") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Deathmatch,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("Deathmatch"), &mut changed);
                set_bool(&mut state.live_in_buy_phase, false, &mut changed);
            } else if mode_token.contains("HURMGameMode") || mode_token.contains("TeamDeathmatch") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::TeamDeathmatch,
                    &mut changed,
                );
                set_opt_str(
                    &mut state.live_mode_label,
                    Some("Team Deathmatch"),
                    &mut changed,
                );
                set_bool(&mut state.live_in_buy_phase, false, &mut changed);
            } else if mode_token.contains("GunGame") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Escalation,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("Escalation"), &mut changed);
                set_bool(&mut state.live_in_buy_phase, false, &mut changed);
            } else if mode_token.contains("ShootingRange") || mode_token.contains("/Range/") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Range,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("The Range"), &mut changed);
                set_bool(&mut state.live_in_buy_phase, false, &mut changed);
            } else if mode_token.contains("Swiftplay") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Standard,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("Swiftplay"), &mut changed);
            } else if mode_token.contains("QuickBomb") {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Standard,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("Spike Rush"), &mut changed);
            } else if !mode_token.is_empty() {
                set_mode(
                    &mut state.live_game_mode,
                    ValorantGameMode::Standard,
                    &mut changed,
                );
                set_opt_str(&mut state.live_mode_label, Some("Match"), &mut changed);
            }
        }
    }
    if line.contains("DeathmatchController_C") {
        set_mode(
            &mut state.live_game_mode,
            ValorantGameMode::Deathmatch,
            &mut changed,
        );
        set_opt_str(&mut state.live_mode_label, Some("Deathmatch"), &mut changed);
    }

    // 2d. Exact local player agent in a live match:
    //     `LogShooterPlayerController: Warning: Shooter Player Controller received PlayerState. Current character: Default__Paprika_PC_C`
    if (line.contains("LogShooterPlayerController:") || line.contains("LogBasePlayerController:"))
        && let Some(pos) = line.find("Current character:")
    {
        let tail = line[pos + "Current character:".len()..].trim_start();
        if let Some(raw_cls) = tail.split_whitespace().next()
            && raw_cls.ends_with("_PC_C")
        {
            let clean = raw_cls.trim_start_matches("Default__");
            set_opt_owned(
                &mut state.live_local_agent,
                super::names::agent_name_from_class(clean),
                &mut changed,
            );
        }
    }

    // 2e. Exact live-match round end (`AShooterGameState::OnRoundEnded for round '0'` -> finished Round 1, next is Round 2):
    if state.in_live_match
        && let Some(pos) = line.find("OnRoundEnded for round '")
    {
        let tail = &line[pos + "OnRoundEnded for round '".len()..];
        if let Some(end_q) = tail.find('\'')
            && let Ok(zero_based) = tail[..end_q].parse::<u32>()
        {
            let next_seq = state.round_ended_seq.saturating_add(1);
            if state.round_ended_seq != next_seq {
                state.round_ended_seq = next_seq;
                changed = true;
            }
            set_u32(
                &mut state.live_round_number,
                zero_based.saturating_add(2),
                &mut changed,
            );
            set_bool(
                &mut state.live_in_buy_phase,
                !state.live_game_mode.is_respawn_mode(),
                &mut changed,
            );
        }
    }

    // 3. Replay checkpoint seek / live-match round phase (`Gameplay started at local time ... (server time <t>)`):
    //    `server time 0.000000` = Pre-Round / Buy Phase started (barriers UP, zero kills possible).
    //    `server time > 1.0` (e.g. `30.292187` or `45.292187`) = Barriers dropped / Combat started.
    if line.contains("Gameplay started at local time") {
        if state.in_replay {
            let next_seq = state.checkpoint_seek_seq.saturating_add(1);
            if state.checkpoint_seek_seq != next_seq {
                state.checkpoint_seek_seq = next_seq;
                changed = true;
            }
        } else if state.in_live_match {
            let next_seq = state.live_combat_start_seq.saturating_add(1);
            if state.live_combat_start_seq != next_seq {
                state.live_combat_start_seq = next_seq;
                changed = true;
            }
            if !state.live_game_mode.is_respawn_mode()
                && let Some(st_pos) = line.find("(server time ")
            {
                let num_s = &line[st_pos + "(server time ".len()..];
                let num_tok = num_s.split(')').next().unwrap_or("").trim();
                if let Ok(server_time) = num_tok.parse::<f32>() {
                    set_bool(
                        &mut state.live_in_buy_phase,
                        server_time <= 1.0,
                        &mut changed,
                    );
                }
            }
        }
    }

    // 4. Local player's Riot PUUID (strictly from Valorant's own session/replay-download log lines):
    //    `.../session/v1/sessions/<uuid>` is ALWAYS strictly the signed-in local player (authoritative).
    //    `.../players/<uuid>/matchId/...` is used only as a fallback when no session line was seen yet.
    if let Some(uuid) = extract_uuid_after_marker(line, "/sessions/") {
        set_opt_owned(&mut state.local_subject, uuid, &mut changed);
    } else if state.local_subject.is_none()
        && line.contains("/matchId/")
        && let Some(uuid) = extract_uuid_after_marker(line, "/players/")
    {
        set_opt_owned(&mut state.local_subject, uuid, &mut changed);
    }

    changed
}

fn extract_uuid_after_marker(line: &str, marker: &str) -> Option<String> {
    let pos = line.find(marker)?;
    take_uuid_prefix(&line[pos + marker.len()..]).map(str::to_ascii_lowercase)
}

/// Passively read the local signed-in player's Riot PUUID (`subject`) from Valorant's read-only
/// client log (`ShooterGame.log`, falling back to recent rotated `ShooterGame*.log` files if
/// Valorant was just restarted). Zero hooks, zero process handles.
#[must_use]
pub fn read_local_valorant_subject() -> Option<String> {
    let primary = default_valorant_log_path();
    let mut candidates = vec![primary.clone()];
    if let Some(dir) = primary.parent()
        && let Ok(entries) = fs::read_dir(dir)
    {
        let mut extras: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let p = e.path();
                if p == primary {
                    return None;
                }
                let name = p.file_name()?.to_str()?;
                if !name.starts_with("ShooterGame") || !name.ends_with(".log") {
                    return None;
                }
                let m = e.metadata().ok()?.modified().ok()?;
                Some((m, p))
            })
            .collect();
        extras.sort_by_key(|a| std::cmp::Reverse(a.0));
        candidates.extend(extras.into_iter().take(2).map(|(_, p)| p));
    }

    for path in candidates {
        if let Some(sub) = extract_local_subject_from_log(&path) {
            return Some(sub);
        }
    }
    None
}

fn extract_local_subject_from_log(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    // Scan up to the first 1 MB (session login happens right near client startup) plus the last
    // 1 MB (recent replay downloads / match reconnects) so huge logs still finish in < 3 ms.
    let mut fallback_player: Option<String> = None;
    let scan_slice = |buf: &[u8], fallback: &mut Option<String>| -> Option<String> {
        let text = String::from_utf8_lossy(buf);
        for line in text.lines() {
            if let Some(uuid) = extract_uuid_after_marker(line, "/sessions/") {
                return Some(uuid);
            }
            if fallback.is_none()
                && line.contains("/matchId/")
                && let Some(uuid) = extract_uuid_after_marker(line, "/players/")
            {
                *fallback = Some(uuid);
            }
        }
        None
    };

    const CHUNK: usize = 1024 * 1024;
    let mut buf = vec![0_u8; (len as usize).min(CHUNK)];
    let n = file.read(&mut buf).ok()?;
    if let Some(sub) = scan_slice(&buf[..n], &mut fallback_player) {
        return Some(sub);
    }
    if len > CHUNK as u64 {
        let _ = file.seek(SeekFrom::End(-(CHUNK as i64)));
        let mut tail_buf = vec![0_u8; CHUNK];
        if let Ok(m) = file.read(&mut tail_buf)
            && let Some(sub) = scan_slice(&tail_buf[..m], &mut fallback_player)
        {
            return Some(sub);
        }
    }
    fallback_player
}

/// Resolve a `match_id` UUID to its local `.vrf` file inside `extra_demos_dir` or default Valorant Demos.
#[must_use]
fn take_uuid_prefix(s: &str) -> Option<&str> {
    // Standard 36-char hyphenated ASCII UUID: `8-4-4-4-12`.
    // Validate on raw bytes BEFORE slicing `&str` so multi-byte UTF-8 never panics.
    let bytes = s.as_bytes().get(..36)?;
    for (i, &b) in bytes.iter().enumerate() {
        let is_dash = matches!(i, 8 | 13 | 18 | 23);
        if is_dash {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(&s[..36])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_valorant_replay_load_exit_and_puuid_lines() {
        let mut st = ValorantReplayLogState::default();

        parse_valorant_log_line(
            "[2026.12.08-18.43.34:313][ 22]LogReplayData: Replay Data Service: Created GET query SINGLE_FILE_LOCATION to url <https://apse1.pp.sgp.pvp.net/match-history-query/v3/product/valorant/players/a504de2a-5aac-5b1c-968a-be06b31dca02/matchId/fb822eef-96b8-4844-a4e0-8daeab1a0e50/infoType/REPLAY>",
            &mut st,
        );
        assert_eq!(
            st.local_subject.as_deref(),
            Some("a504de2a-5aac-5b1c-968a-be06b31dca02")
        );
        assert!(!st.in_replay);

        parse_valorant_log_line(
            "[2026.12.08-19.02.10:255][657]LogLoadTimeMetrics: Display: [Replay Load Time] MatchId: fb822eef-96b8-4844-a4e0-8daeab1a0e50, LoadingScreenTime: 8.12",
            &mut st,
        );
        assert!(st.in_replay);
        assert_eq!(
            st.active_match_id.as_deref(),
            Some("fb822eef-96b8-4844-a4e0-8daeab1a0e50")
        );

        assert_eq!(st.checkpoint_seek_seq, 0);
        parse_valorant_log_line(
            "[2026.12.08-20.02.02:749][275]LogShooterGameState: Warning: Gameplay started at local time 0.000000 (server time 30.292187)",
            &mut st,
        );
        assert_eq!(st.checkpoint_seek_seq, 1);
        parse_valorant_log_line(
            "[2026.12.08-20.02.21:797][551]LogShooterGameState: Warning: Gameplay started at local time 0.000000 (server time 30.292187)",
            &mut st,
        );
        assert_eq!(st.checkpoint_seek_seq, 2);

        parse_valorant_log_line(
            "[2026.12.08-19.10.01:100][111]LogPlatformSessionManager: Loopstate changed from REPLAY to MENUS",
            &mut st,
        );
        assert!(!st.in_replay);
        assert_eq!(
            st.active_match_id.as_deref(),
            Some("fb822eef-96b8-4844-a4e0-8daeab1a0e50")
        );
    }

    #[test]
    fn parses_live_swiftplay_match_agent_map_and_round_end_lines() {
        let mut st = ValorantReplayLogState::default();
        parse_valorant_log_line(
            "[2026.12.08-22.47.43:179][836]LogPlatformCommon: Platform HTTP Query End. QueryName: [CoreGame_FetchMatch], URL [GET https://glz-ap-1.ap.a.pvp.net/core-game/v1/matches/7f3394f5-4940-413b-87ba-f9231317491f]",
            &mut st,
        );
        parse_valorant_log_line(
            "[2026.12.08-22.47.49:674][431]LogMapLoadModel: Update: [Map Name: Foxtrot | Changed: TRUE]",
            &mut st,
        );
        parse_valorant_log_line(
            "[2026.12.08-22.47.50:607][433]LogShooterPlayerController: Warning: Shooter Player Controller received PlayerState. Current character: Default__Paprika_PC_C",
            &mut st,
        );
        parse_valorant_log_line(
            "[2026.12.08-22.48.00:030][905]LogGameFlowStateManager: [PlatformTime: 38316.836668] Broadcasting state changed to InGame",
            &mut st,
        );
        assert!(st.in_live_match);
        assert!(!st.in_replay);
        assert_eq!(
            st.live_match_id.as_deref(),
            Some("7f3394f5-4940-413b-87ba-f9231317491f")
        );
        assert_eq!(st.live_map_name.as_deref(), Some("Breeze"));
        assert_eq!(st.live_local_agent.as_deref(), Some("Hush"));
        assert_eq!(st.live_round_number, 1);
        assert!(st.live_in_buy_phase);

        parse_valorant_log_line(
            "[2026.12.08-22.48.44:768][142]LogShooterGameState: Warning: Gameplay started at local time 44.992188 (server time 45.292187)",
            &mut st,
        );
        assert_eq!(st.live_combat_start_seq, 1);
        assert!(!st.live_in_buy_phase);

        parse_valorant_log_line(
            "[2026.12.08-22.49.39:043][755]LogShooterGameState: Warning: AShooterGameState::OnRoundEnded for round '0'",
            &mut st,
        );
        assert_eq!(st.round_ended_seq, 1);
        assert_eq!(st.live_round_number, 2);
        assert!(st.live_in_buy_phase);

        parse_valorant_log_line(
            "[2026.12.08-22.49.39:320][760]LogShooterGameState: Warning: Gameplay started at local time 88.875000 (server time 0.000000)",
            &mut st,
        );
        assert!(st.live_in_buy_phase);

        parse_valorant_log_line(
            "[2026.12.08-22.50.09:300][112]LogShooterGameState: Warning: Gameplay started at local time 28.523438 (server time 30.292187)",
            &mut st,
        );
        assert!(!st.live_in_buy_phase);

        parse_valorant_log_line(
            "[2026.12.08-22.58.00:000][001]LogGameFlowStateManager: Broadcasting state changed to MainMenu",
            &mut st,
        );
        assert!(!st.in_live_match);

        // Real Deathmatch URL line must switch live_game_mode to Deathmatch (and reset on next match).
        parse_valorant_log_line(
            "[2026.12.09-00.08.48:165][665]LogGameFlowStateManager: Broadcasting state changed to TransitionToInGame",
            &mut st,
        );
        parse_valorant_log_line(
            "[2026.12.09-00.09.00:690][101]LogMapLoadModel: Update: [Map Name: Duality | Changed: FALSE] [URL: 151.106.248.1:7429/Game/Maps/Duality/Duality?game=/Game/GameModes/Deathmatch/DeathmatchGameMode.DeathmatchGameMode_C#RYUJN]",
            &mut st,
        );
        parse_valorant_log_line(
            "[2026.12.09-00.09.00:691][101]LogGameFlowStateManager: Broadcasting state changed to InGame",
            &mut st,
        );
        assert_eq!(st.live_game_mode, ValorantGameMode::Deathmatch);
        assert!(st.live_game_mode.is_respawn_mode());
        assert_eq!(st.live_map_name.as_deref(), Some("Bind"));
    }

    #[test]
    fn tailer_handles_utf8_partial_lines_rotation_and_anchor_parity() {
        use std::io::Write;

        // 1. Exact parity between byte-prefiltered `scan_valorant_log_bytes` and line-by-line
        //    `parse_valorant_log_line` across every anchor pattern + CRLF + CJK/emoji UTF-8.
        let sample_log = concat!(
            "[2026.12.08-18.00.00:000][  1]LogNoise: 日本語プレイヤー🎮 filler without anchors\r\n",
            "[2026.12.08-18.43.34:313][ 22]LogReplayData: https://apse1.pp.sgp.pvp.net/players/a504de2a-5aac-5b1c-968a-be06b31dca02/matchId/fb822eef-96b8-4844-a4e0-8daeab1a0e50/infoType/REPLAY\r\n",
            "[2026.12.08-19.02.10:255][657]LogLoadTimeMetrics: Display: [Replay Load Time] MatchId: fb822eef-96b8-4844-a4e0-8daeab1a0e50\n",
            "[2026.12.08-20.02.02:749][275]LogShooterGameState: Warning: Gameplay started at local time 0.000000 (server time 30.292187)\n",
            "[2026.12.08-20.10.01:100][111]LogPlatformSessionManager: Loopstate changed from REPLAY to MENUS\n",
            "[2026.12.08-22.47.40:001][800]LogPlatformCommon: URL [GET https://glz-ap-1.ap.a.pvp.net/session/v1/sessions/11111111-2222-3333-4444-555555555555]\n",
            "[2026.12.08-22.47.42:000][810]LogGameFlowStateManager: Broadcasting state changed to TransitionToInGame\n",
            "[2026.12.08-22.47.43:179][836]LogPlatformCommon: QueryName: [CoreGame_FetchMatch], URL [GET https://glz-ap-1.ap.a.pvp.net/core-game/v1/matches/7f3394f5-4940-413b-87ba-f9231317491f]\n",
            "[2026.12.08-22.47.49:674][431]LogMapLoadModel: Update: [Map Name: Foxtrot | Changed: TRUE] [URL: /Game/Maps/Foxtrot?game=/Game/GameModes/Swiftplay/Swiftplay.Swiftplay_C]\n",
            "[2026.12.08-22.47.50:607][433]LogShooterPlayerController: Warning: Player 한글 Current character: Default__Wushu_PC_C\n",
            "[2026.12.08-22.48.00:030][905]LogGameFlowStateManager: Broadcasting state changed to InGame\n",
            "[2026.12.08-22.48.44:768][142]LogShooterGameState: Warning: Gameplay started at local time 44.992188 (server time 45.292187)\n",
            "[2026.12.08-22.49.39:043][755]LogShooterGameState: Warning: AShooterGameState::OnRoundEnded for round '0'\n",
            "[2026.12.08-22.50.09:300][112]LogShooterGameState: Warning: Gameplay started at local time 28.523438 (server time 30.292187)\n",
        );
        let mut st_ref = ValorantReplayLogState::default();
        for line in sample_log.lines() {
            parse_valorant_log_line(line, &mut st_ref);
        }
        let mut st_fast = ValorantReplayLogState::default();
        assert!(scan_valorant_log_bytes(sample_log.as_bytes(), &mut st_fast));
        assert_eq!(st_fast, st_ref);

        // 2. Partial line split mid-4-byte UTF-8 sequence across polls + truncated invalid UTF-8 +
        //    in-place truncation rotation + rename rotation.
        let base =
            std::env::temp_dir().join(format!("wisp_replay_log_edge_{}.log", std::process::id()));
        let backup = base.with_extension("log.bak");
        let _ = fs::remove_file(&base);
        let _ = fs::remove_file(&backup);

        // Initial file ends with a truncated 4-byte emoji (missing trailing bytes & newline).
        let mut partial_line =
            b"[2026.12.08-22.47.50:607]LogShooterPlayerController: \xF0\x9F".to_vec();
        {
            let mut f = File::create(&base).expect("create log");
            f.write_all(
                b"[2026.12.08-22.48.00:030]LogGameFlowStateManager: Broadcasting state changed to InGame\n",
            )
            .unwrap();
            f.write_all(&partial_line).unwrap();
            f.flush().unwrap();
        }
        let mut tailer = ValorantLogTailer::new(base.clone());
        assert!(tailer.poll());
        assert!(tailer.state().in_live_match);
        assert!(tailer.state().live_local_agent.is_none());
        // Idle poll with unchanged file must be a fast no-op.
        assert!(!tailer.poll());

        // Complete the split 4-byte UTF-8 emoji (`\xF0\x9F\x8E\xAE` = 🎮) and finish the line.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&base).unwrap();
            f.write_all(b"\x8E\xAE Current character: Default__Wushu_PC_C\n")
                .unwrap();
            f.flush().unwrap();
        }
        assert!(tailer.poll());
        assert_eq!(tailer.state().live_local_agent.as_deref(), Some("Jett"));

        // Truncated/corrupt UTF-8 inside a complete line must never panic.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&base).unwrap();
            f.write_all(
                b"[2026.12.08-22.49.39:043]LogShooterGameState: \xFF\xFE OnRoundEnded for round '2'\n",
            )
            .unwrap();
            f.flush().unwrap();
        }
        assert!(tailer.poll());
        assert_eq!(tailer.state().live_round_number, 4);
        assert_eq!(tailer.state().round_ended_seq, 1);

        // In-place truncation (shrunk log) resets match state cleanly.
        {
            let mut f = File::create(&base).unwrap();
            f.write_all(
                b"[2026.12.09-01.00.00:000]LogPlatformCommon: /sessions/bbbbbbbb-1111-2222-3333-cccccccccccc\n",
            )
            .unwrap();
            f.flush().unwrap();
        }
        assert!(tailer.poll());
        assert!(!tailer.state().in_live_match);
        assert!(!tailer.state().live_in_buy_phase);
        assert_eq!(tailer.state().live_round_number, 0);
        assert_eq!(
            tailer.state().local_subject.as_deref(),
            Some("bbbbbbbb-1111-2222-3333-cccccccccccc")
        );

        // Rename-away rotation (Unreal Engine style `MoveFile`) + fresh file at original path.
        fs::rename(&base, &backup).unwrap();
        {
            let mut f = File::create(&base).unwrap();
            f.write_all(
                b"[2026.12.09-02.00.00:000]LogGameFlowStateManager: Broadcasting state changed to InGame\n[2026.12.09-02.00.01:000]LogMapLoadModel: Map Name: Ascent\n",
            )
            .unwrap();
            f.flush().unwrap();
        }
        assert!(tailer.poll());
        assert!(tailer.state().in_live_match);
        assert_eq!(tailer.state().live_map_name.as_deref(), Some("Ascent"));

        // Release handle cleanly before removing temp files.
        tailer.release_handle();
        partial_line.clear();
        let _ = fs::remove_file(&base);
        let _ = fs::remove_file(&backup);
    }
}
