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
    last_offset: u64,
    initialized: bool,
    state: ValorantReplayLogState,
}

impl ValorantLogTailer {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_offset: 0,
            initialized: false,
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

    /// Poll `ShooterGame.log` for newly appended lines. Returns `true` if `self.state` changed
    /// since the previous poll.
    pub fn poll(&mut self) -> bool {
        let Ok(meta) = fs::metadata(&self.path) else {
            return false;
        };
        let file_len = meta.len();
        if self.initialized && file_len == self.last_offset {
            return false;
        }

        let Ok(mut file) = File::open(&self.path) else {
            return false;
        };

        // On first poll (or after Valorant restarted and truncated ShooterGame.log), scan the tail
        // (up to 1.5 MiB) so we pick up both an already-open replay and the local player's PUUID.
        const INITIAL_TAIL_BYTES: u64 = 1_536 * 1024;
        let read_start = if !self.initialized || file_len < self.last_offset {
            if file_len < self.last_offset {
                self.state.in_replay = false;
                self.state.active_match_id = None;
                self.state.in_live_match = false;
                self.state.live_match_id = None;
                self.state.live_local_agent = None;
                self.state.live_game_mode = ValorantGameMode::Standard;
                self.state.live_mode_label = None;
                self.state.live_round_number = 0;
            }
            file_len.saturating_sub(INITIAL_TAIL_BYTES)
        } else {
            self.last_offset
        };

        if file.seek(SeekFrom::Start(read_start)).is_err() {
            return false;
        }

        // Cap per-poll incremental reads to 2 MiB so a burst log never stalls the overlay thread.
        let to_read = (file_len - read_start).min(2 * 1024 * 1024) as usize;
        let mut buf = vec![0_u8; to_read];
        let Ok(n) = file.read(&mut buf) else {
            return false;
        };
        self.last_offset = read_start + n as u64;
        self.initialized = true;

        let text = String::from_utf8_lossy(&buf[..n]);
        let prev = self.state.clone();
        for line in text.lines() {
            parse_valorant_log_line(line, &mut self.state);
        }
        self.state != prev
    }
}

/// Parse one `ShooterGame.log` line into `state`.
pub fn parse_valorant_log_line(line: &str, state: &mut ValorantReplayLogState) {
    // 1. Exact loaded replay match ID:
    //    `LogLoadTimeMetrics: Display: [Replay Load Time] MatchId: fb822eef-96b8-4844-a4e0-8daeab1a0e50, LoadingScreenTime: 8.12`
    if let Some(pos) = line.find("[Replay Load Time]")
        && let Some(mid_pos) = line[pos..].find("MatchId:")
    {
        let tail = line[pos + mid_pos + "MatchId:".len()..].trim_start();
        if let Some(uuid) = take_uuid_prefix(tail) {
            state.active_match_id = Some(uuid.to_ascii_lowercase());
            state.in_replay = true;
        }
    }

    // 2. Replay & Live Match flow-state transitions (`LogGameFlowStateManager`):
    if line.contains("Loopstate changed from MENUS to REPLAY")
        || line.contains("Transitioning from MainMenu to TransitionToWatchingReplay")
        || line.contains("Transitioning from TransitionToWatchingReplay to WatchingReplay")
        || line.contains("Broadcasting state changed to WatchingReplay")
    {
        state.in_replay = true;
        state.in_live_match = false;
    } else if line.contains("Broadcasting state changed to TransitionToInGame") {
        state.in_replay = false;
        state.in_live_match = false;
        state.live_round_number = 1;
        state.live_local_agent = None;
        state.live_game_mode = ValorantGameMode::Standard;
        state.live_mode_label = None;
        state.live_in_buy_phase = false;
    } else if line.contains("Broadcasting state changed to InGame") {
        state.in_replay = false;
        state.in_live_match = true;
        state.live_in_buy_phase = !state.live_game_mode.is_respawn_mode();
        if state.live_round_number == 0 {
            state.live_round_number = 1;
        }
    } else if line.contains("Loopstate changed from REPLAY to MENUS")
        || line.contains("Transitioning from WatchingReplay to ")
        || line.contains("Broadcasting state changed to MainMenu")
        || line.contains("Broadcasting state changed to TransitionToMainMenu")
    {
        state.in_replay = false;
        state.in_live_match = false;
        state.live_in_buy_phase = false;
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
                    state.live_game_mode = ValorantGameMode::Range;
                    state.live_mode_label = Some("The Range".into());
                }
                state.live_map_name = Some(super::names::map_name_from_level(raw_map));
            }
        }
        if let Some(pos) = line.find("?game=") {
            let game_url = &line[pos + "?game=".len()..];
            let mode_token = game_url
                .split(|c: char| c == '?' || c == '#' || c == ']' || c.is_whitespace())
                .next()
                .unwrap_or("");
            if mode_token.contains("DeathmatchGameMode") {
                state.live_game_mode = ValorantGameMode::Deathmatch;
                state.live_mode_label = Some("Deathmatch".into());
                state.live_in_buy_phase = false;
            } else if mode_token.contains("HURMGameMode") || mode_token.contains("TeamDeathmatch") {
                state.live_game_mode = ValorantGameMode::TeamDeathmatch;
                state.live_mode_label = Some("Team Deathmatch".into());
                state.live_in_buy_phase = false;
            } else if mode_token.contains("GunGame") {
                state.live_game_mode = ValorantGameMode::Escalation;
                state.live_mode_label = Some("Escalation".into());
                state.live_in_buy_phase = false;
            } else if mode_token.contains("ShootingRange") || mode_token.contains("/Range/") {
                state.live_game_mode = ValorantGameMode::Range;
                state.live_mode_label = Some("The Range".into());
                state.live_in_buy_phase = false;
            } else if mode_token.contains("Swiftplay") {
                state.live_game_mode = ValorantGameMode::Standard;
                state.live_mode_label = Some("Swiftplay".into());
            } else if mode_token.contains("QuickBomb") {
                state.live_game_mode = ValorantGameMode::Standard;
                state.live_mode_label = Some("Spike Rush".into());
            } else if !mode_token.is_empty() {
                state.live_game_mode = ValorantGameMode::Standard;
                state.live_mode_label = Some("Match".into());
            }
        }
    }
    if line.contains("DeathmatchController_C") {
        state.live_game_mode = ValorantGameMode::Deathmatch;
        state.live_mode_label = Some("Deathmatch".into());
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
            state.live_local_agent = Some(super::names::agent_name_from_class(clean));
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
            state.round_ended_seq = state.round_ended_seq.saturating_add(1);
            state.live_round_number = zero_based.saturating_add(2);
            state.live_in_buy_phase = !state.live_game_mode.is_respawn_mode();
        }
    }

    // 3. Replay checkpoint seek / live-match round phase (`Gameplay started at local time ... (server time <t>)`):
    //    `server time 0.000000` = Pre-Round / Buy Phase started (barriers UP, zero kills possible).
    //    `server time > 1.0` (e.g. `30.292187` or `45.292187`) = Barriers dropped / Combat started.
    if line.contains("Gameplay started at local time") {
        if state.in_replay {
            state.checkpoint_seek_seq = state.checkpoint_seek_seq.saturating_add(1);
        } else if state.in_live_match {
            state.live_combat_start_seq = state.live_combat_start_seq.saturating_add(1);
            if !state.live_game_mode.is_respawn_mode()
                && let Some(st_pos) = line.find("(server time ")
            {
                let num_s = &line[st_pos + "(server time ".len()..];
                let num_tok = num_s.split(')').next().unwrap_or("").trim();
                if let Ok(server_time) = num_tok.parse::<f32>() {
                    state.live_in_buy_phase = server_time <= 1.0;
                }
            }
        }
    }

    // 4. Local player's Riot PUUID (strictly from Valorant's own session/replay-download log lines):
    //    `.../session/v1/sessions/<uuid>` is ALWAYS strictly the signed-in local player (authoritative).
    //    `.../players/<uuid>/matchId/...` is used only as a fallback when no session line was seen yet.
    if let Some(uuid) = extract_uuid_after_marker(line, "/sessions/") {
        state.local_subject = Some(uuid);
    } else if state.local_subject.is_none()
        && line.contains("/matchId/")
        && let Some(uuid) = extract_uuid_after_marker(line, "/players/")
    {
        state.local_subject = Some(uuid);
    }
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
}
