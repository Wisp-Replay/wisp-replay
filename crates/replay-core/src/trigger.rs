use serde::{Deserialize, Serialize};

use crate::time::{HNS_PER_SECOND, QpcTimestamp};

/// Action emitted by live auto-clipping trackers (Valorant killfeed / CS2 GSI) to Wisp's
/// Instant Replay engine supervisor.
#[derive(Clone, Debug, Eq, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum AutoClipDirective {
    /// Stamp an in-memory bookmark on the shared QPC clock (exported into the saved clip).
    AddBookmark {
        qpc_hns: QpcTimestamp,
        label: String,
    },
    /// Create or extend a pending auto-clip in [`PendingTriggerQueue`] (merges chained multi-kills).
    UpsertClip {
        trigger: ReplayTrigger,
        max_total_secs: u16,
    },
    /// Round or life ended: shorten remaining trailing tail on `merge_key` so clips flush promptly.
    ShortenRoundTail { merge_key: String, tail_secs: u16 },
}

/// External clip save trigger shared by manual hotkeys (MVP) and Phase 2 game-event detectors.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReplayTrigger {
    /// Shared QPC 100ns timestamp when the triggering event or hotkey occurred.
    pub trigger_qpc_hns: QpcTimestamp,
    /// Human-readable clip tag (e.g., `"manual"`, `"valorant-3k"`, `"valorant-ace"`).
    pub label: String,
    /// Seconds to include before `trigger_qpc_hns`.
    pub pre_sec: u16,
    /// Seconds to wait after `trigger_qpc_hns` before flushing the GOP ring buffer.
    pub post_sec: u16,
    /// Optional game name persisted into `.wisp-library.toml` (e.g. `"Valorant"`).
    #[serde(default)]
    pub game: Option<String>,
    /// Optional captured foreground process executable used for automatic game identification.
    #[serde(default)]
    pub game_exe: Option<String>,
    /// Optional mode label persisted into `.wisp-library.toml` (e.g. `"Deathmatch"`, `"Swiftplay"`).
    #[serde(default)]
    pub game_mode: Option<String>,
    /// Optional human-readable map name persisted into `.wisp-library.toml` (e.g. `"Lotus"`).
    #[serde(default)]
    pub map_name: Option<String>,
    /// Optional highlight badges persisted into `.wisp-library.toml` (e.g. `["3K", "KNIFE"]`).
    #[serde(default)]
    pub event_tags: Vec<String>,
    /// Optional exact match UUID for automatic `.vrf` replay linking.
    #[serde(default)]
    pub match_id: Option<String>,
    /// Optional 1-based match round number.
    #[serde(default)]
    pub round: Option<u32>,
    /// Optional merge key (e.g. `"valorant-r3"`) allowing chained kills in the same round to
    /// extend this pending clip and upgrade its label instead of writing duplicate MP4s.
    #[serde(default)]
    pub merge_key: Option<String>,
    /// Optional local player agent name (e.g. `"Hush"`) persisted for automatic `.vrf` POV lock.
    #[serde(default)]
    pub local_agent: Option<String>,
}

impl ReplayTrigger {
    fn manual_with_label(trigger_qpc_hns: QpcTimestamp, label: &str, pre_sec: u16) -> Self {
        Self {
            trigger_qpc_hns,
            label: label.to_string(),
            pre_sec,
            post_sec: 0,
            game: None,
            game_exe: None,
            game_mode: None,
            map_name: None,
            event_tags: Vec::new(),
            match_id: None,
            round: None,
            merge_key: None,
            local_agent: None,
        }
    }

    /// Create a manual instant-replay trigger covering the configured long lookback with zero tail delay.
    #[must_use]
    pub fn manual(trigger_qpc_hns: QpcTimestamp, lookback_secs: u16) -> Self {
        Self::manual_with_label(trigger_qpc_hns, "manual", lookback_secs)
    }

    /// Create a short-clip manual trigger (`10..=30 s`) tagged `"short"` so quick highlights
    /// stay distinct from full-buffer long clips.
    #[must_use]
    pub fn short_clip(trigger_qpc_hns: QpcTimestamp, short_secs: u16) -> Self {
        Self::manual_with_label(trigger_qpc_hns, "short", short_secs)
    }

    /// Create an auto-detected game-event clip trigger with optional merge key & sidecar metadata.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn auto_event(
        trigger_qpc_hns: QpcTimestamp,
        label: impl Into<String>,
        pre_sec: u16,
        post_sec: u16,
        game: impl Into<String>,
        event_tags: Vec<String>,
        match_id: Option<String>,
        round: Option<u32>,
        merge_key: Option<String>,
    ) -> Self {
        Self {
            trigger_qpc_hns,
            label: label.into(),
            pre_sec,
            post_sec,
            game: Some(game.into()),
            game_exe: None,
            game_mode: None,
            map_name: None,
            event_tags,
            match_id,
            round,
            merge_key,
            local_agent: None,
        }
    }

    /// QPC timestamp at which this trigger becomes ready to flush (`trigger + post_sec`).
    #[must_use]
    pub const fn flush_ready_qpc_hns(&self) -> QpcTimestamp {
        QpcTimestamp::from_hns(
            self.trigger_qpc_hns
                .as_hns()
                .saturating_add((self.post_sec as i64) * HNS_PER_SECOND),
        )
    }

    /// Total seconds to snapshot backwards from `flush_ready_qpc_hns` (`pre_sec + post_sec`).
    #[must_use]
    pub const fn total_clip_secs(&self) -> u16 {
        self.pre_sec.saturating_add(self.post_sec)
    }
}

/// Queue holding triggers waiting for their optional `post_sec` tail window to complete.
#[derive(Debug, Default)]
pub struct PendingTriggerQueue {
    pending: Vec<ReplayTrigger>,
}

impl PendingTriggerQueue {
    pub fn push(&mut self, trigger: ReplayTrigger) {
        self.pending.push(trigger);
    }

    /// Insert `trigger` or — when another pending trigger already shares its `merge_key` — extend
    /// that pending clip so chained events (e.g., `Kill -> 2K -> 3K -> 4K -> Ace`) flush as ONE
    /// merged highlight clip covering from the earliest `pre_sec` through the latest `post_sec`
    /// (capped by `max_total_secs`).
    pub fn upsert_or_extend(&mut self, trigger: ReplayTrigger, max_total_secs: u16) {
        if let Some(ref key) = trigger.merge_key
            && let Some(existing) = self
                .pending
                .iter_mut()
                .find(|p| p.merge_key.as_deref() == Some(key.as_str()))
        {
            let earliest_start_hns = existing
                .trigger_qpc_hns
                .as_hns()
                .saturating_sub(i64::from(existing.pre_sec) * HNS_PER_SECOND)
                .min(
                    trigger
                        .trigger_qpc_hns
                        .as_hns()
                        .saturating_sub(i64::from(trigger.pre_sec) * HNS_PER_SECOND),
                );
            let latest_trigger_hns = existing
                .trigger_qpc_hns
                .as_hns()
                .max(trigger.trigger_qpc_hns.as_hns());
            let min_pre = i64::from(existing.pre_sec);
            let max_pre = i64::from(max_total_secs).max(min_pre);
            let new_pre = ((latest_trigger_hns - earliest_start_hns + HNS_PER_SECOND - 1)
                / HNS_PER_SECOND)
                .clamp(min_pre, max_pre) as u16;
            let new_post = trigger
                .post_sec
                .min(max_total_secs.saturating_sub(new_pre).max(2));

            let existing_best_rank = best_kill_rank(&existing.event_tags);
            let incoming_best_rank = best_kill_rank(&trigger.event_tags);

            existing.trigger_qpc_hns = QpcTimestamp::from_hns(latest_trigger_hns);
            existing.pre_sec = new_pre;
            existing.post_sec = new_post;
            if incoming_best_rank >= existing_best_rank {
                existing.label = trigger.label;
            }
            if existing.game.is_none() {
                existing.game = trigger.game;
            }
            if existing.game_mode.is_none() {
                existing.game_mode = trigger.game_mode;
            }
            if existing.map_name.is_none() {
                existing.map_name = trigger.map_name;
            }
            if existing.match_id.is_none() {
                existing.match_id = trigger.match_id;
            }
            if existing.round.is_none() {
                existing.round = trigger.round;
            }
            if existing.local_agent.is_none() {
                existing.local_agent = trigger.local_agent;
            }
            for tag in trigger.event_tags {
                if let Some(new_rank) = kill_tier_rank(&tag) {
                    let existing_best = best_kill_rank(&existing.event_tags);
                    if new_rank > existing_best {
                        existing.event_tags.retain(|t| kill_tier_rank(t).is_none());
                        existing.event_tags.insert(0, tag);
                    } else if new_rank == existing_best
                        && !existing
                            .event_tags
                            .iter()
                            .any(|t| t.eq_ignore_ascii_case(&tag))
                    {
                        existing.event_tags.insert(0, tag);
                    }
                } else if !existing
                    .event_tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(&tag))
                {
                    existing.event_tags.push(tag);
                }
            }
            return;
        }
        self.pending.push(trigger);
    }

    /// Shorten the remaining tail wait for any pending trigger matching `merge_key` to at most
    /// `tail_secs` from `now_qpc_hns` (e.g., when a round ends cleanly so an Ace saves promptly).
    pub fn shorten_tail_for_merge_key(
        &mut self,
        merge_key: &str,
        now_qpc_hns: QpcTimestamp,
        tail_secs: u16,
    ) {
        let cap_ready_hns = now_qpc_hns
            .as_hns()
            .saturating_add(i64::from(tail_secs) * HNS_PER_SECOND);
        for p in &mut self.pending {
            if p.merge_key.as_deref() == Some(merge_key)
                && p.flush_ready_qpc_hns().as_hns() > cap_ready_hns
            {
                let rem_secs =
                    ((cap_ready_hns - p.trigger_qpc_hns.as_hns()).max(0) + HNS_PER_SECOND - 1)
                        / HNS_PER_SECOND;
                p.post_sec = rem_secs.min(i64::from(u16::MAX)) as u16;
            }
        }
    }

    /// Pop all triggers whose `trigger_qpc_hns + post_sec` has been reached by `now_qpc_hns`.
    pub fn pop_ready(&mut self, now_qpc_hns: QpcTimestamp) -> Vec<ReplayTrigger> {
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            if now_qpc_hns >= self.pending[i].flush_ready_qpc_hns() {
                ready.push(self.pending.remove(i));
            } else {
                i += 1;
            }
        }
        ready
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

fn best_kill_rank(tags: &[String]) -> u8 {
    tags.iter()
        .filter_map(|t| kill_tier_rank(t))
        .max()
        .unwrap_or(0)
}

fn kill_tier_rank(tag: &str) -> Option<u8> {
    if tag.eq_ignore_ascii_case("KILL") {
        return Some(1);
    }
    if tag.eq_ignore_ascii_case("ACE") {
        return Some(5);
    }
    let upper = tag.to_ascii_uppercase();
    if let Some(num) = upper.strip_suffix('K')
        && let Ok(n) = num.parse::<u8>()
        && n >= 2
    {
        return Some(n);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_trigger_fires_immediately_and_event_trigger_waits_for_post_sec() {
        let mut queue = PendingTriggerQueue::default();
        let t0 = QpcTimestamp::from_hns(10 * HNS_PER_SECOND);
        queue.push(ReplayTrigger::manual(t0, 60));
        queue.push(ReplayTrigger::auto_event(
            t0,
            "cs2-kill",
            15,
            5,
            "CS2",
            vec!["KILL".into()],
            None,
            None,
            None,
        ));

        let ready_now = queue.pop_ready(t0);
        assert_eq!(ready_now.len(), 1);
        assert_eq!(ready_now[0].label, "manual");
        assert_eq!(queue.len(), 1);

        // 4 seconds later: still waiting.
        assert!(
            queue
                .pop_ready(QpcTimestamp::from_hns(14 * HNS_PER_SECOND))
                .is_empty()
        );

        // 5 seconds later: ready with 20s total span (15 pre + 5 post).
        let ready_later = queue.pop_ready(QpcTimestamp::from_hns(15 * HNS_PER_SECOND));
        assert_eq!(ready_later.len(), 1);
        assert_eq!(ready_later[0].label, "cs2-kill");
        assert_eq!(ready_later[0].total_clip_secs(), 20);
        assert!(queue.is_empty());
    }

    #[test]
    fn multikill_upsert_merges_chained_kills_into_single_clip_and_shortens_on_round_end() {
        let mut queue = PendingTriggerQueue::default();
        let key = Some("val-r4".to_string());

        // Kill 1 at t=20s (pre=15s -> covers from t=5s, post=8s -> ready at t=28s)
        queue.upsert_or_extend(
            ReplayTrigger::auto_event(
                QpcTimestamp::from_hns(20 * HNS_PER_SECOND),
                "valorant-kill",
                15,
                8,
                "Valorant",
                vec!["KILL".into()],
                Some("match-123".into()),
                Some(4),
                key.clone(),
            ),
            60,
        );
        // Kill 2 at t=24s (KNIFE) -> merges into same single clip, now covers t=5s..32s!
        queue.upsert_or_extend(
            ReplayTrigger::auto_event(
                QpcTimestamp::from_hns(24 * HNS_PER_SECOND),
                "valorant-2k",
                15,
                8,
                "Valorant",
                vec!["2K".into(), "KNIFE".into()],
                Some("match-123".into()),
                Some(4),
                key.clone(),
            ),
            60,
        );
        // Kill 3 at t=27s -> still 1 pending clip!
        queue.upsert_or_extend(
            ReplayTrigger::auto_event(
                QpcTimestamp::from_hns(27 * HNS_PER_SECOND),
                "valorant-3k",
                15,
                8,
                "Valorant",
                vec!["3K".into()],
                Some("match-123".into()),
                Some(4),
                key,
            ),
            60,
        );
        assert_eq!(queue.len(), 1);

        // Round ends at t=28s -> shorten tail to 2s (flushes cleanly at t=30s instead of t=35s)
        queue.shorten_tail_for_merge_key("val-r4", QpcTimestamp::from_hns(28 * HNS_PER_SECOND), 2);
        assert!(
            queue
                .pop_ready(QpcTimestamp::from_hns(29 * HNS_PER_SECOND))
                .is_empty()
        );
        let flushed = queue.pop_ready(QpcTimestamp::from_hns(30 * HNS_PER_SECOND));
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].label, "valorant-3k");
        assert_eq!(flushed[0].event_tags, vec!["3K", "KNIFE"]);
        assert_eq!(flushed[0].pre_sec, 22); // covers back to t=5s from t=27s
        assert_eq!(flushed[0].post_sec, 3); // ready at t=30s
    }

    #[test]
    fn upsert_or_extend_never_panics_when_existing_pre_exceeds_max_total_secs() {
        let mut queue = PendingTriggerQueue::default();
        let key = Some("val-dm-s1".to_string());
        // Existing trigger already has `pre_sec = 59`, while caller passes `max_total_secs = 57`.
        queue.upsert_or_extend(
            ReplayTrigger::auto_event(
                QpcTimestamp::from_hns(60 * HNS_PER_SECOND),
                "valorant-5k",
                59,
                7,
                "Valorant",
                vec!["5K".into()],
                None,
                Some(1),
                key.clone(),
            ),
            57,
        );
        queue.upsert_or_extend(
            ReplayTrigger::auto_event(
                QpcTimestamp::from_hns(62 * HNS_PER_SECOND),
                "valorant-6k",
                60,
                7,
                "Valorant",
                vec!["6K".into()],
                None,
                Some(1),
                key,
            ),
            57,
        );
        let ready = queue.pop_ready(QpcTimestamp::from_hns(70 * HNS_PER_SECOND));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].label, "valorant-6k");
        assert_eq!(ready[0].event_tags, vec!["6K"]);
        assert_eq!(ready[0].pre_sec, 59);
    }
}
