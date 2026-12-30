//! Pure-Rust, zero-`unsafe` Counter-Strike 2 Game State Integration (GSI) parser and stateful
//! auto-clipping engine.
//!
//! Translates Valve's official localhost HTTP JSON payloads into Wisp [`Cs2AutoClipDirective`]s
//! (`AddBookmark`, `UpsertClip`, `ShortenRoundTail`) for seamless single-clip round merging via
//! [`replay_core::PendingTriggerQueue`].

use replay_core::{Cs2AutoClipConfig, HNS_PER_SECOND, QpcTimestamp, ReplayTrigger};
use serde_json::Value;

use super::weapons::{classify_cs2_weapon, format_cs2_map_name, format_cs2_mode_name};

pub use replay_core::AutoClipDirective as Cs2AutoClipDirective;

/// Live CS2 match context mirrored to Wisp so manual hotkey clips during CS2 also receive
/// accurate game/map/mode/round sidecar tags.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Cs2LiveContext {
    pub map_name: String,
    pub mode_name: String,
    pub round_number: u32,
    pub phase: String,
    pub local_steamid: Option<String>,
}

/// Parsed subset of one Valve Counter-Strike 2 Game State Integration JSON payload.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GsiPayload {
    pub provider_steamid: Option<String>,
    pub provider_timestamp: Option<u64>,
    pub map_name_raw: String,
    pub map_mode_raw: String,
    pub map_phase: String,
    pub map_round: u32,
    pub round_phase: String,
    pub player_steamid: Option<String>,
    pub health: Option<u32>,
    pub flashed: u32,
    pub round_kills: Option<u32>,
    pub round_killhs: u32,
    pub active_weapon_name: Option<String>,
    pub active_weapon_type: Option<String>,
    pub match_kills: Option<u32>,
    pub match_deaths: Option<u32>,
    pub match_mvps: Option<u32>,
}

impl GsiPayload {
    /// Parse a Valve CS2 GSI JSON object defensively (missing/partial blocks during menu or
    /// loading screens are tolerated without error).
    #[must_use]
    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let provider_steamid = obj
            .get("provider")
            .and_then(|p| p.get("steamid"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let provider_timestamp = obj
            .get("provider")
            .and_then(|p| p.get("timestamp"))
            .and_then(Value::as_u64);

        let map = obj.get("map");
        let map_name_raw = map
            .and_then(|m| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let map_mode_raw = map
            .and_then(|m| m.get("mode"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let map_phase = map
            .and_then(|m| m.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let map_round = map
            .and_then(|m| m.get("round"))
            .and_then(Value::as_u64)
            .and_then(|r| u32::try_from(r).ok())
            .unwrap_or(0);

        let round = obj.get("round");
        let round_phase = round
            .and_then(|r| r.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        let player = obj.get("player");
        let player_steamid = player
            .and_then(|p| p.get("steamid"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let state = player.and_then(|p| p.get("state"));
        let health = state
            .and_then(|s| s.get("health"))
            .and_then(Value::as_u64)
            .and_then(|h| u32::try_from(h).ok());
        let flashed = state
            .and_then(|s| s.get("flashed"))
            .and_then(Value::as_u64)
            .and_then(|f| u32::try_from(f).ok())
            .unwrap_or(0);
        let round_kills = state
            .and_then(|s| s.get("round_kills"))
            .and_then(Value::as_u64)
            .and_then(|k| u32::try_from(k).ok());
        let round_killhs = state
            .and_then(|s| s.get("round_killhs"))
            .and_then(Value::as_u64)
            .and_then(|k| u32::try_from(k).ok())
            .unwrap_or(0);

        let active_weapon = player
            .and_then(|p| p.get("weapons"))
            .and_then(Value::as_object)
            .and_then(|weapons| {
                weapons.values().find(|w| {
                    w.get("state")
                        .and_then(Value::as_str)
                        .is_some_and(|st| st.eq_ignore_ascii_case("active"))
                })
            });
        let active_weapon_name = active_weapon
            .and_then(|w| w.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let active_weapon_type = active_weapon
            .and_then(|w| w.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let stats = player.and_then(|p| p.get("match_stats"));
        let match_kills = stats
            .and_then(|s| s.get("kills"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let match_deaths = stats
            .and_then(|s| s.get("deaths"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let match_mvps = stats
            .and_then(|s| s.get("mvps"))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());

        Some(Self {
            provider_steamid,
            provider_timestamp,
            map_name_raw,
            map_mode_raw,
            map_phase,
            map_round,
            round_phase,
            player_steamid,
            health,
            flashed,
            round_kills,
            round_killhs,
            active_weapon_name,
            active_weapon_type,
            match_kills,
            match_deaths,
            match_mvps,
        })
    }

    /// True iff the payload's `player` block describes the local client (`provider.steamid`),
    /// NOT a teammate or opponent currently being spectated.
    #[must_use]
    pub fn is_local_player(&self) -> bool {
        match (
            self.provider_steamid.as_deref(),
            self.player_steamid.as_deref(),
        ) {
            (Some(prov), Some(pl)) if !prov.is_empty() => prov == pl,
            _ => false,
        }
    }

    /// 1-based CS2 round number corrected for Valve's post-round `map.round` increment:
    /// during `freezetime`/`live`, `map.round` is 0-based (`+ 1`); once `round.phase == "over"`,
    /// CS2 immediately increments `map.round`, so `map.round.max(1)` stays pinned to the finished round.
    #[must_use]
    pub fn effective_round_number(&self) -> u32 {
        if self.map_name_raw.is_empty() {
            return 0;
        }
        if self.round_phase == "over" {
            self.map_round.max(1)
        } else {
            self.map_round.saturating_add(1)
        }
    }

    #[must_use]
    pub fn is_deathmatch(&self) -> bool {
        self.map_mode_raw.eq_ignore_ascii_case("deathmatch")
    }

    #[must_use]
    pub fn is_live_match_phase(&self) -> bool {
        self.map_phase == "live"
    }
}

/// Stateful CS2 GSI tracker emitting Wisp bookmarks, merged round clips, and round-end flushes.
#[derive(Debug)]
pub struct Cs2GsiTracker {
    buffer_lookback_secs: u16,
    session_id: u32,
    current_map_raw: String,
    current_mode_raw: String,
    current_round: u32,
    prev_round_phase: String,
    // Round-based state
    prev_round_kills: Option<u32>,
    prev_round_killhs: u32,
    prev_health: Option<u32>,
    prev_mvps: Option<u32>,
    round_first_kill_qpc: Option<QpcTimestamp>,
    active_merge_key: Option<String>,
    // Deathmatch life-streak state
    dm_life_seq: u32,
    dm_life_kills: u32,
    dm_first_kill_qpc: Option<QpcTimestamp>,
    prev_match_kills: Option<u32>,
    prev_match_deaths: Option<u32>,
    live_ctx: Option<Cs2LiveContext>,
}

impl Default for Cs2GsiTracker {
    fn default() -> Self {
        Self::new(60)
    }
}

impl Cs2GsiTracker {
    #[must_use]
    pub fn new(buffer_lookback_secs: u16) -> Self {
        Self {
            buffer_lookback_secs: buffer_lookback_secs.max(15),
            session_id: 1,
            current_map_raw: String::new(),
            current_mode_raw: String::new(),
            current_round: 0,
            prev_round_phase: String::new(),
            prev_round_kills: None,
            prev_round_killhs: 0,
            prev_health: None,
            prev_mvps: None,
            round_first_kill_qpc: None,
            active_merge_key: None,
            dm_life_seq: 1,
            dm_life_kills: 0,
            dm_first_kill_qpc: None,
            prev_match_kills: None,
            prev_match_deaths: None,
            live_ctx: None,
        }
    }

    pub fn set_buffer_lookback_secs(&mut self, lookback_secs: u16) {
        self.buffer_lookback_secs = lookback_secs.max(15);
    }

    #[must_use]
    pub fn live_context(&self) -> Option<&Cs2LiveContext> {
        self.live_ctx.as_ref()
    }

    /// Process one authenticated Valve CS2 GSI payload stamped with Wisp's monotonic QPC clock.
    pub fn observe(
        &mut self,
        cfg: &Cs2AutoClipConfig,
        payload: &GsiPayload,
        now_qpc: QpcTimestamp,
    ) -> Vec<Cs2AutoClipDirective> {
        let mut out = Vec::new();

        // Update live match context for UI status and manual clip metadata enrichment.
        if payload.map_name_raw.is_empty() {
            self.live_ctx = None;
            if let Some(mk) = self.active_merge_key.take() {
                out.push(Cs2AutoClipDirective::ShortenRoundTail {
                    merge_key: mk,
                    tail_secs: 2,
                });
            }
            self.reset_match_state();
            return out;
        }

        let map_display = format_cs2_map_name(&payload.map_name_raw);
        let mode_display = format_cs2_mode_name(&payload.map_mode_raw);
        let round_num = payload.effective_round_number();

        self.live_ctx = Some(Cs2LiveContext {
            map_name: map_display.clone(),
            mode_name: mode_display.clone(),
            round_number: if payload.is_deathmatch() {
                0
            } else {
                round_num
            },
            phase: if !payload.round_phase.is_empty() && payload.is_live_match_phase() {
                payload.round_phase.clone()
            } else {
                payload.map_phase.clone()
            },
            local_steamid: payload.provider_steamid.clone(),
        });

        // Detect new match (map change, mode change, or round rewind on rematch/restart).
        let map_changed = !self.current_map_raw.is_empty()
            && (!self
                .current_map_raw
                .eq_ignore_ascii_case(&payload.map_name_raw)
                || !self
                    .current_mode_raw
                    .eq_ignore_ascii_case(&payload.map_mode_raw));
        let round_rewound = !payload.is_deathmatch()
            && self.current_round > 1
            && round_num > 0
            && round_num < self.current_round;
        if map_changed || round_rewound {
            if let Some(mk) = self.active_merge_key.take() {
                out.push(Cs2AutoClipDirective::ShortenRoundTail {
                    merge_key: mk,
                    tail_secs: 2,
                });
            }
            self.session_id = self.session_id.saturating_add(1);
            self.reset_match_state();
        }
        self.current_map_raw = payload.map_name_raw.clone();
        self.current_mode_raw = payload.map_mode_raw.clone();

        // Never auto-clip during warmup, intermission, or gameover; flush any trailing final round.
        if !payload.is_live_match_phase() {
            if payload.map_phase == "gameover"
                && let Some(mk) = self.active_merge_key.take()
            {
                out.push(Cs2AutoClipDirective::ShortenRoundTail {
                    merge_key: mk,
                    tail_secs: 3,
                });
            }
            self.reset_round_counters();
            self.prev_round_phase = payload.round_phase.clone();
            return out;
        }

        // Deathmatch has no rounds: track life-streaks only if explicitly opted-in.
        if payload.is_deathmatch() {
            if cfg.clip_deathmatch && cfg.enabled && cfg.any_event_enabled() {
                self.observe_deathmatch(
                    cfg,
                    payload,
                    &map_display,
                    &mode_display,
                    now_qpc,
                    &mut out,
                );
            }
            return out;
        }

        // Detect round-end transition even while dead/spectating so a 3K/4K/Ace flushes cleanly!
        let entered_round_over = payload.round_phase == "over" && self.prev_round_phase != "over";
        let entered_freezetime =
            payload.round_phase == "freezetime" && self.prev_round_phase != "freezetime";
        let advanced_round = self.current_round > 0 && round_num > self.current_round;

        if entered_freezetime || advanced_round {
            if let Some(mk) = self.active_merge_key.take() {
                out.push(Cs2AutoClipDirective::ShortenRoundTail {
                    merge_key: mk,
                    tail_secs: 2,
                });
            }
            self.reset_round_counters();
        }

        self.current_round = round_num;
        self.prev_round_phase = payload.round_phase.clone();

        if entered_round_over && let Some(ref mk) = self.active_merge_key {
            out.push(Cs2AutoClipDirective::ShortenRoundTail {
                merge_key: mk.clone(),
                tail_secs: 3,
            });
        }

        // Hard anti-spectate invariant: ignore player stats whenever spectating another player.
        if !payload.is_local_player() {
            // If we were alive on the previous tick and instantly switched to spectating on death,
            // CS2 sometimes omits the health=0 frame on the local player; handle cleanly via
            // `match_stats.deaths` only when local player returns, never using a spectator's stats.
            return out;
        }

        if !cfg.enabled || !cfg.any_event_enabled() {
            self.seed_local_baselines(payload);
            return out;
        }

        let max_total_secs = self.effective_max_clip_secs(cfg);
        let round_merge_key = format!("cs2-s{}-r{}", self.session_id, round_num.max(1));

        // 1. Kill & Multi-Kill tracking (`round_kills` + `round_killhs` + active weapon).
        if let Some(kills_now) = payload.round_kills {
            let prev_kills = self.prev_round_kills.replace(kills_now);
            let prev_hs = self.prev_round_killhs;
            self.prev_round_killhs = payload.round_killhs;

            if let Some(old_kills) = prev_kills
                && kills_now > old_kills
            {
                if old_kills == 0 || self.round_first_kill_qpc.is_none() {
                    self.round_first_kill_qpc = Some(now_qpc);
                }
                self.emit_kill_event(
                    cfg,
                    payload,
                    kills_now,
                    payload.round_killhs > prev_hs,
                    self.round_first_kill_qpc,
                    now_qpc,
                    max_total_secs,
                    Some(round_num.max(1)),
                    &round_merge_key,
                    &mode_display,
                    &map_display,
                    &mut out,
                );
            }
        }

        // 2. Round MVP tracking (`match_stats.mvps` delta).
        if let Some(mvps_now) = payload.match_mvps {
            let prev_mvps = self.prev_mvps.replace(mvps_now);
            if let Some(old_mvps) = prev_mvps
                && mvps_now > old_mvps
                && cfg.mvp
            {
                out.push(Cs2AutoClipDirective::AddBookmark {
                    qpc_hns: now_qpc,
                    label: "Round MVP".into(),
                });
                let pre_sec = self.backdated_pre_sec(
                    cfg.pre_sec,
                    cfg.post_sec,
                    max_total_secs,
                    self.round_first_kill_qpc,
                    now_qpc,
                );
                let mut trigger = ReplayTrigger::auto_event(
                    now_qpc,
                    "cs2-mvp",
                    pre_sec,
                    cfg.post_sec.min(4),
                    "CS2",
                    vec!["MVP".into()],
                    None,
                    Some(round_num.max(1)),
                    Some(round_merge_key.clone()),
                );
                trigger.game_mode = Some(mode_display.clone());
                trigger.map_name = Some(map_display.clone());
                self.active_merge_key = Some(round_merge_key.clone());
                out.push(Cs2AutoClipDirective::UpsertClip {
                    trigger,
                    max_total_secs,
                });
            }
        }

        // 3. Own Death tracking (health `> 0 -> 0` or `match_stats.deaths` delta).
        let died_via_health = if let Some(hp) = payload.health {
            let prev = self.prev_health.replace(hp);
            prev.is_some_and(|old| old > 0) && hp == 0
        } else {
            false
        };
        let died_via_stats = if let Some(d_now) = payload.match_deaths {
            let prev = self.prev_match_deaths.replace(d_now);
            prev.is_some_and(|old| d_now > old)
        } else {
            false
        };
        let local_died = (died_via_health || died_via_stats)
            && matches!(payload.round_phase.as_str(), "live" | "over");

        if local_died && cfg.death {
            out.push(Cs2AutoClipDirective::AddBookmark {
                qpc_hns: now_qpc,
                label: "Death".into(),
            });
            let mut trigger = ReplayTrigger::auto_event(
                now_qpc,
                "cs2-death",
                cfg.pre_sec,
                cfg.post_sec.min(5),
                "CS2",
                vec!["DEATH".into()],
                None,
                Some(round_num.max(1)),
                Some(round_merge_key.clone()),
            );
            trigger.game_mode = Some(mode_display);
            trigger.map_name = Some(map_display);
            self.active_merge_key = Some(round_merge_key);
            out.push(Cs2AutoClipDirective::UpsertClip {
                trigger,
                max_total_secs,
            });
        }

        out
    }

    /// Flush any pending CS2 clip cleanly (e.g., when GSI disconnects or shuts down).
    pub fn flush_active_clip(&mut self) -> Option<Cs2AutoClipDirective> {
        self.active_merge_key
            .take()
            .map(|merge_key| Cs2AutoClipDirective::ShortenRoundTail {
                merge_key,
                tail_secs: 2,
            })
    }

    fn observe_deathmatch(
        &mut self,
        cfg: &Cs2AutoClipConfig,
        payload: &GsiPayload,
        map_display: &str,
        mode_display: &str,
        now_qpc: QpcTimestamp,
        out: &mut Vec<Cs2AutoClipDirective>,
    ) {
        if !payload.is_local_player() {
            return;
        }
        let max_total_secs = self.effective_max_clip_secs(cfg);
        let dm_merge_key = format!("cs2-dm-s{}-l{}", self.session_id, self.dm_life_seq);

        if let Some(mk_now) = payload.match_kills {
            let prev_mk = self.prev_match_kills.replace(mk_now);
            let prev_hs = self.prev_round_killhs;
            self.prev_round_killhs = payload.round_killhs;

            if let Some(old_mk) = prev_mk
                && mk_now > old_mk
            {
                let delta = mk_now - old_mk;
                if self.dm_life_kills == 0 {
                    self.dm_first_kill_qpc = Some(now_qpc);
                }
                self.dm_life_kills = self.dm_life_kills.saturating_add(delta);
                let streak = self.dm_life_kills;
                self.emit_kill_event(
                    cfg,
                    payload,
                    streak,
                    payload.round_killhs > prev_hs,
                    self.dm_first_kill_qpc,
                    now_qpc,
                    max_total_secs,
                    None,
                    &dm_merge_key,
                    mode_display,
                    map_display,
                    out,
                );
            }
        }

        // Death in Deathmatch ends the current life-streak cleanly.
        let died = payload
            .health
            .map(|hp| {
                let prev = self.prev_health.replace(hp);
                prev.is_some_and(|old| old > 0) && hp == 0
            })
            .unwrap_or(false);
        if died {
            if let Some(mk) = self.active_merge_key.take() {
                out.push(Cs2AutoClipDirective::ShortenRoundTail {
                    merge_key: mk,
                    tail_secs: 2,
                });
            }
            self.dm_life_kills = 0;
            self.dm_first_kill_qpc = None;
            self.dm_life_seq = self.dm_life_seq.saturating_add(1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_kill_event(
        &mut self,
        cfg: &Cs2AutoClipConfig,
        payload: &GsiPayload,
        kill_count: u32,
        is_hs: bool,
        first_kill_qpc: Option<QpcTimestamp>,
        now_qpc: QpcTimestamp,
        max_total_secs: u16,
        round_num: Option<u32>,
        merge_key: &str,
        mode_display: &str,
        map_display: &str,
        out: &mut Vec<Cs2AutoClipDirective>,
    ) {
        let (weapon_label, is_knife, is_zeus, is_utility) = classify_active_weapon(payload);
        let is_flashed = payload.flashed >= 120;

        if has_any_kill_trigger(cfg) {
            out.push(Cs2AutoClipDirective::AddBookmark {
                qpc_hns: now_qpc,
                label: format_kill_bookmark(
                    kill_count,
                    &weapon_label,
                    is_hs,
                    is_knife,
                    is_zeus,
                    is_utility,
                    is_flashed,
                ),
            });
        }

        let matched = kill_tier_enabled(cfg, kill_count)
            || (is_hs && cfg.headshot)
            || (is_knife && cfg.knife_kill)
            || (is_zeus && cfg.zeus_kill)
            || (is_utility && cfg.utility_kill)
            || self.active_merge_key.as_deref() == Some(merge_key);

        if matched {
            let pre_sec = self.backdated_pre_sec(
                cfg.pre_sec,
                cfg.post_sec,
                max_total_secs,
                first_kill_qpc,
                now_qpc,
            );
            let mut tags = vec![kill_tier_tag(kill_count)];
            if is_hs {
                tags.push("HS".into());
            }
            if is_knife {
                tags.push("KNIFE".into());
            }
            if is_zeus {
                tags.push("ZEUS".into());
            }
            if is_utility {
                tags.push("UTIL".into());
            }
            if is_flashed {
                tags.push("FLASHED".into());
            }
            let mut trigger = ReplayTrigger::auto_event(
                now_qpc,
                kill_clip_label(kill_count, is_knife, is_zeus, is_utility),
                pre_sec,
                cfg.post_sec,
                "CS2",
                tags,
                None,
                round_num,
                Some(merge_key.to_string()),
            );
            trigger.game_mode = Some(mode_display.to_string());
            trigger.map_name = Some(map_display.to_string());
            self.active_merge_key = Some(merge_key.to_string());
            out.push(Cs2AutoClipDirective::UpsertClip {
                trigger,
                max_total_secs,
            });
        }
    }

    fn seed_local_baselines(&mut self, payload: &GsiPayload) {
        if let Some(k) = payload.round_kills {
            self.prev_round_kills = Some(k);
        }
        self.prev_round_killhs = payload.round_killhs;
        if let Some(hp) = payload.health {
            self.prev_health = Some(hp);
        }
        if let Some(m) = payload.match_mvps {
            self.prev_mvps = Some(m);
        }
        if let Some(mk) = payload.match_kills {
            self.prev_match_kills = Some(mk);
        }
        if let Some(md) = payload.match_deaths {
            self.prev_match_deaths = Some(md);
        }
    }

    fn reset_round_counters(&mut self) {
        self.prev_round_kills = Some(0);
        self.prev_round_killhs = 0;
        self.round_first_kill_qpc = None;
    }

    fn reset_match_state(&mut self) {
        self.current_map_raw.clear();
        self.current_mode_raw.clear();
        self.current_round = 0;
        self.prev_round_phase.clear();
        self.prev_round_kills = None;
        self.prev_round_killhs = 0;
        self.prev_health = None;
        self.prev_mvps = None;
        self.round_first_kill_qpc = None;
        self.dm_life_kills = 0;
        self.dm_first_kill_qpc = None;
        self.dm_life_seq = 1;
        self.prev_match_kills = None;
        self.prev_match_deaths = None;
    }

    fn effective_max_clip_secs(&self, cfg: &Cs2AutoClipConfig) -> u16 {
        let desired = cfg
            .pre_sec
            .saturating_add(cfg.post_sec)
            .saturating_add(cfg.merge_window_sec);
        let buf_cap = self.buffer_lookback_secs.saturating_sub(2).max(15);
        desired.min(buf_cap)
    }

    fn backdated_pre_sec(
        &self,
        base_pre: u16,
        post_sec: u16,
        max_total_secs: u16,
        first_kill_qpc: Option<QpcTimestamp>,
        now_qpc: QpcTimestamp,
    ) -> u16 {
        let span_secs = first_kill_qpc
            .map(|first| {
                let dhns = now_qpc.as_hns().saturating_sub(first.as_hns()).max(0);
                ((dhns + HNS_PER_SECOND - 1) / HNS_PER_SECOND).min(i64::from(u16::MAX)) as u16
            })
            .unwrap_or(0);
        let max_pre = max_total_secs
            .saturating_sub(post_sec)
            .max(base_pre.min(max_total_secs));
        base_pre.saturating_add(span_secs).min(max_pre)
    }
}

fn has_any_kill_trigger(cfg: &Cs2AutoClipConfig) -> bool {
    cfg.kill
        || cfg.double_kill
        || cfg.triple_kill
        || cfg.quadra_kill
        || cfg.ace
        || cfg.headshot
        || cfg.knife_kill
        || cfg.zeus_kill
        || cfg.utility_kill
}

fn kill_tier_enabled(cfg: &Cs2AutoClipConfig, kills: u32) -> bool {
    match kills {
        0 => false,
        1 => cfg.kill,
        2 => cfg.double_kill || cfg.kill,
        3 => cfg.triple_kill || cfg.kill,
        4 => cfg.quadra_kill || cfg.kill,
        _ => cfg.ace || cfg.kill,
    }
}

fn kill_tier_tag(kills: u32) -> String {
    match kills {
        1 => "KILL".into(),
        2 => "2K".into(),
        3 => "3K".into(),
        4 => "4K".into(),
        5 => "ACE".into(),
        n => format!("{n}K"),
    }
}

fn kill_clip_label(kills: u32, is_knife: bool, is_zeus: bool, is_utility: bool) -> String {
    if kills >= 5 {
        "cs2-ace".into()
    } else if kills == 4 {
        "cs2-4k".into()
    } else if kills == 3 {
        "cs2-3k".into()
    } else if is_knife {
        "cs2-knife".into()
    } else if is_zeus {
        "cs2-zeus".into()
    } else if is_utility {
        "cs2-util".into()
    } else if kills == 2 {
        "cs2-2k".into()
    } else {
        "cs2-kill".into()
    }
}

fn classify_active_weapon(payload: &GsiPayload) -> (String, bool, bool, bool) {
    let raw_name = payload.active_weapon_name.as_deref().unwrap_or("");
    let raw_type = payload.active_weapon_type.as_deref().unwrap_or("");
    let is_knife = raw_type.eq_ignore_ascii_case("Knife")
        || raw_name.to_ascii_lowercase().contains("knife")
        || raw_name.to_ascii_lowercase().contains("bayonet");
    let is_zeus =
        raw_name.eq_ignore_ascii_case("weapon_taser") || raw_type.eq_ignore_ascii_case("Taser");
    let is_utility = raw_type.eq_ignore_ascii_case("Grenade");

    let spec = classify_cs2_weapon(raw_name);
    let label = if is_knife {
        "Knife".into()
    } else if is_zeus {
        "Zeus".into()
    } else if spec.display_name != "Unknown" {
        spec.display_name.to_string()
    } else if !raw_name.is_empty() {
        raw_name
            .strip_prefix("weapon_")
            .unwrap_or(raw_name)
            .to_ascii_uppercase()
    } else {
        String::new()
    };

    (label, is_knife, is_zeus, is_utility)
}

fn format_kill_bookmark(
    kills: u32,
    weapon_label: &str,
    is_hs: bool,
    is_knife: bool,
    is_zeus: bool,
    is_utility: bool,
    is_flashed: bool,
) -> String {
    let tier = match kills {
        1 => "Kill".to_string(),
        2 => "2K".to_string(),
        3 => "3K".to_string(),
        4 => "4K".to_string(),
        5 => "ACE".to_string(),
        n => format!("{n}K"),
    };
    let mut parts = vec![tier];
    if !weapon_label.is_empty() {
        parts.push(weapon_label.to_string());
    }
    let mut text = parts.join(" · ");
    if is_hs && !is_knife && !is_zeus {
        text.push_str(" [HS]");
    }
    if is_knife {
        text.push_str(" (KNIFE)");
    } else if is_zeus {
        text.push_str(" (ZEUS)");
    } else if is_utility {
        text.push_str(" (UTIL)");
    }
    if is_flashed {
        text.push_str(" (FLASHED)");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::PendingTriggerQueue;
    use serde_json::json;

    fn qpc(secs: i64) -> QpcTimestamp {
        QpcTimestamp::from_hns(secs * HNS_PER_SECOND)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_payload(
        provider_id: &str,
        player_id: &str,
        map: &str,
        mode: &str,
        map_phase: &str,
        map_round: u32,
        round_phase: &str,
        health: u32,
        round_kills: u32,
        round_killhs: u32,
        weapon_name: &str,
        weapon_type: &str,
        match_kills: u32,
        mvps: u32,
    ) -> GsiPayload {
        let v = json!({
            "auth": { "token": "secret" },
            "provider": { "steamid": provider_id },
            "map": { "name": map, "mode": mode, "phase": map_phase, "round": map_round },
            "round": { "phase": round_phase },
            "player": {
                "steamid": player_id,
                "name": "WispPlayer",
                "team": "CT",
                "state": {
                    "health": health,
                    "flashed": 0,
                    "smoked": 0,
                    "round_kills": round_kills,
                    "round_killhs": round_killhs
                },
                "weapons": {
                    "weapon_0": {
                        "name": weapon_name,
                        "type": weapon_type,
                        "state": "active"
                    }
                },
                "match_stats": {
                    "kills": match_kills,
                    "assists": 0,
                    "deaths": 0,
                    "mvps": mvps
                }
            }
        });
        GsiPayload::from_json(&v).expect("valid payload")
    }

    #[test]
    fn triple_only_mode_backdates_pre_window_to_kill_one_and_merges_to_ace() {
        let mut cfg = Cs2AutoClipConfig {
            enabled: true,
            kill: false,
            double_kill: false,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            headshot: false,
            knife_kill: true,
            zeus_kill: true,
            utility_kill: true,
            mvp: false,
            death: false,
            pre_sec: 15,
            post_sec: 7,
            merge_window_sec: 45,
            ..Default::default()
        };
        let _ = cfg.validate();

        let mut tracker = Cs2GsiTracker::new(120);
        let mut queue = PendingTriggerQueue::default();

        // Seed round 5 at 0 kills
        let p0 = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            4,
            "live",
            100,
            0,
            0,
            "weapon_ak47",
            "Rifle",
            5,
            0,
        );
        assert!(tracker.observe(&cfg, &p0, qpc(100)).is_empty());

        // Kill 1 at t=110s -> bookmark only, no clip yet
        let p1 = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            4,
            "live",
            100,
            1,
            1,
            "weapon_ak47",
            "Rifle",
            6,
            0,
        );
        let d1 = tracker.observe(&cfg, &p1, qpc(110));
        assert_eq!(d1.len(), 1);
        assert!(
            matches!(&d1[0], Cs2AutoClipDirective::AddBookmark { label, .. } if label.contains("AK-47 [HS]"))
        );

        // Kill 2 at t=118s -> bookmark only, still no clip yet
        let p2 = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            4,
            "live",
            100,
            2,
            1,
            "weapon_ak47",
            "Rifle",
            7,
            0,
        );
        let d2 = tracker.observe(&cfg, &p2, qpc(118));
        assert_eq!(d2.len(), 1);
        assert!(
            matches!(&d2[0], Cs2AutoClipDirective::AddBookmark { label, .. } if label.starts_with("2K"))
        );

        // Kill 3 at t=125s -> triggers 3K and back-dates pre_sec = 15 + (125 - 110) = 30s!
        let p3 = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            4,
            "live",
            100,
            3,
            2,
            "weapon_ak47",
            "Rifle",
            8,
            0,
        );
        let d3 = tracker.observe(&cfg, &p3, qpc(125));
        assert_eq!(d3.len(), 2);
        if let Cs2AutoClipDirective::UpsertClip {
            trigger,
            max_total_secs,
        } = &d3[1]
        {
            assert_eq!(trigger.label, "cs2-3k");
            assert_eq!(trigger.pre_sec, 30);
            assert_eq!(trigger.round, Some(5));
            assert_eq!(trigger.map_name.as_deref(), Some("Mirage"));
            assert_eq!(trigger.event_tags, vec!["3K", "HS"]);
            queue.upsert_or_extend(trigger.clone(), *max_total_secs);
        } else {
            panic!("expected UpsertClip for 3K");
        }

        // Kill 4 + 5 (Ace) at t=132s -> extends SAME pending clip!
        let p5 = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            4,
            "live",
            100,
            5,
            3,
            "weapon_ak47",
            "Rifle",
            10,
            0,
        );
        let d5 = tracker.observe(&cfg, &p5, qpc(132));
        if let Cs2AutoClipDirective::UpsertClip {
            trigger,
            max_total_secs,
        } = &d5[1]
        {
            queue.upsert_or_extend(trigger.clone(), *max_total_secs);
        } else {
            panic!("expected UpsertClip for Ace");
        }
        assert_eq!(queue.len(), 1);

        // Round transitions to `over` (note CS2 bumps map.round 4 -> 5!) at t=133s -> shortens tail to 3s!
        let p_over = make_payload(
            "100",
            "100",
            "de_mirage",
            "competitive",
            "live",
            5,
            "over",
            100,
            5,
            3,
            "weapon_ak47",
            "Rifle",
            10,
            1,
        );
        let d_over = tracker.observe(&cfg, &p_over, qpc(133));
        assert!(d_over.iter().any(|d| matches!(
            d,
            Cs2AutoClipDirective::ShortenRoundTail { tail_secs: 3, .. }
        )));
        for d in d_over {
            if let Cs2AutoClipDirective::ShortenRoundTail {
                merge_key,
                tail_secs,
            } = d
            {
                queue.shorten_tail_for_merge_key(&merge_key, qpc(133), tail_secs);
            }
        }
        let flushed = queue.pop_ready(qpc(136));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].label, "cs2-ace");
        assert_eq!(flushed[0].event_tags, vec!["ACE", "HS"]);
        assert_eq!(flushed[0].pre_sec, 37); // covers back to t=95s (15s before Kill 1 at t=110s)!
        cfg.enabled = false;
    }

    #[test]
    fn suppresses_spectating_warmup_midround_join_and_default_deathmatch() {
        let cfg = Cs2AutoClipConfig {
            enabled: true,
            kill: true,
            ..Default::default()
        };
        let mut tracker = Cs2GsiTracker::new(60);

        // Joining mid-round with 3 kills already on board -> no fake kill!
        let p_join = make_payload(
            "100",
            "100",
            "de_inferno",
            "competitive",
            "live",
            2,
            "live",
            100,
            3,
            2,
            "weapon_awp",
            "Sniper",
            8,
            0,
        );
        assert!(tracker.observe(&cfg, &p_join, qpc(10)).is_empty());

        // Spectating teammate ("200" != "100") getting 4 kills -> suppressed!
        let p_spec = make_payload(
            "100",
            "200",
            "de_inferno",
            "competitive",
            "live",
            2,
            "live",
            100,
            4,
            2,
            "weapon_awp",
            "Sniper",
            12,
            0,
        );
        assert!(tracker.observe(&cfg, &p_spec, qpc(12)).is_empty());

        // Warmup kills -> suppressed!
        let p_warm0 = make_payload(
            "100",
            "100",
            "de_inferno",
            "competitive",
            "warmup",
            0,
            "live",
            100,
            0,
            0,
            "weapon_ak47",
            "Rifle",
            0,
            0,
        );
        let p_warm1 = make_payload(
            "100",
            "100",
            "de_inferno",
            "competitive",
            "warmup",
            0,
            "live",
            100,
            1,
            1,
            "weapon_ak47",
            "Rifle",
            1,
            0,
        );
        assert!(tracker.observe(&cfg, &p_warm0, qpc(20)).is_empty());
        assert!(tracker.observe(&cfg, &p_warm1, qpc(22)).is_empty());

        // Deathmatch suppressed by default (`clip_deathmatch = false`)!
        let p_dm0 = make_payload(
            "100",
            "100",
            "de_dust2",
            "deathmatch",
            "live",
            0,
            "live",
            100,
            0,
            0,
            "weapon_ak47",
            "Rifle",
            5,
            0,
        );
        let p_dm1 = make_payload(
            "100",
            "100",
            "de_dust2",
            "deathmatch",
            "live",
            0,
            "live",
            100,
            1,
            1,
            "weapon_ak47",
            "Rifle",
            6,
            0,
        );
        assert!(tracker.observe(&cfg, &p_dm0, qpc(30)).is_empty());
        assert!(tracker.observe(&cfg, &p_dm1, qpc(32)).is_empty());
    }

    #[test]
    fn detects_headshot_knife_zeus_mvp_death_and_optional_deathmatch_streaks() {
        let cfg = Cs2AutoClipConfig {
            enabled: true,
            kill: false,
            double_kill: true,
            headshot: true,
            knife_kill: true,
            zeus_kill: true,
            mvp: true,
            death: true,
            clip_deathmatch: true,
            ..Default::default()
        };
        let mut tracker = Cs2GsiTracker::new(60);

        let p0 = make_payload(
            "1",
            "1",
            "de_nuke",
            "competitive",
            "live",
            0,
            "live",
            100,
            0,
            0,
            "weapon_knife_karambit",
            "Knife",
            0,
            0,
        );
        assert!(tracker.observe(&cfg, &p0, qpc(10)).is_empty());

        // Knife kill triggers even with `kill = false`
        let p1 = make_payload(
            "1",
            "1",
            "de_nuke",
            "competitive",
            "live",
            0,
            "live",
            100,
            1,
            0,
            "weapon_knife_karambit",
            "Knife",
            1,
            0,
        );
        let d1 = tracker.observe(&cfg, &p1, qpc(15));
        assert!(d1.iter().any(|d| matches!(d, Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "cs2-knife" && trigger.event_tags.contains(&"KNIFE".to_string()))));

        // Zeus kill adds ZEUS tag
        let p2 = make_payload(
            "1",
            "1",
            "de_nuke",
            "competitive",
            "live",
            0,
            "live",
            100,
            2,
            0,
            "weapon_taser",
            "Taser",
            2,
            0,
        );
        let d2 = tracker.observe(&cfg, &p2, qpc(20));
        assert!(d2.iter().any(|d| matches!(d, Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.event_tags.contains(&"ZEUS".to_string()))));

        // Own death (`health 100 -> 0`) emits Death trigger
        let p3 = make_payload(
            "1",
            "1",
            "de_nuke",
            "competitive",
            "live",
            0,
            "live",
            0,
            2,
            0,
            "weapon_taser",
            "Taser",
            2,
            0,
        );
        let d3 = tracker.observe(&cfg, &p3, qpc(25));
        assert!(d3.iter().any(|d| matches!(d, Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.event_tags.contains(&"DEATH".to_string()))));

        // Round MVP delta emits MVP tag
        let p4 = make_payload(
            "1",
            "1",
            "de_nuke",
            "competitive",
            "live",
            1,
            "over",
            0,
            2,
            0,
            "weapon_taser",
            "Taser",
            2,
            1,
        );
        let d4 = tracker.observe(&cfg, &p4, qpc(26));
        assert!(d4.iter().any(|d| matches!(d, Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.event_tags.contains(&"MVP".to_string()))));

        // Deathmatch life-streak resets on death when `clip_deathmatch = true`
        // Switching map flushes the previous de_nuke round clip without emitting any fake DM kill.
        let dm0 = make_payload(
            "1",
            "1",
            "de_dust2",
            "deathmatch",
            "live",
            0,
            "live",
            100,
            0,
            0,
            "weapon_deagle",
            "Pistol",
            10,
            0,
        );
        let dm1 = make_payload(
            "1",
            "1",
            "de_dust2",
            "deathmatch",
            "live",
            0,
            "live",
            100,
            1,
            1,
            "weapon_deagle",
            "Pistol",
            11,
            0,
        );
        let dm_die = make_payload(
            "1",
            "1",
            "de_dust2",
            "deathmatch",
            "live",
            0,
            "live",
            0,
            1,
            1,
            "weapon_deagle",
            "Pistol",
            11,
            0,
        );
        let d_dm0 = tracker.observe(&cfg, &dm0, qpc(50));
        assert!(
            d_dm0
                .iter()
                .all(|d| matches!(d, Cs2AutoClipDirective::ShortenRoundTail { .. }))
        );
        let d_dm1 = tracker.observe(&cfg, &dm1, qpc(55));
        assert!(d_dm1.iter().any(|d| matches!(d, Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.event_tags.contains(&"HS".to_string()))));
        let d_die = tracker.observe(&cfg, &dm_die, qpc(58));
        assert!(
            d_die
                .iter()
                .any(|d| matches!(d, Cs2AutoClipDirective::ShortenRoundTail { .. }))
        );
    }
}
