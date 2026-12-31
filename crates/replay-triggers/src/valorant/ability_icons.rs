//! Embedded offline atlas of official Valorant agent portraits (`20×20` RGBA) and skill icons
//! (`C`, `Q`, `E`, `X` as `28×28` 8-bit alpha masks).
//!
//! Packed at build prep time via `_tools/fetch_valorant_icons.py` (~144 KB total, 30 playable
//! agents, zero runtime network access).

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const RAW_ATLAS: &[u8] = include_bytes!("../../assets/valorant_ability_icons.bin");
const MAGIC: &[u8; 8] = b"WISPAB02";

/// Standard Valorant ability keybind slot (`C` = Grenade, `Q` = Ability1, `E` = Ability2, `X` = Ultimate).
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum AbilitySlot {
    /// `C` slot (`Grenade` / UE `Ability_4` or `Ability_C`).
    C,
    /// `Q` slot (`Ability1` / UE `Ability_Q`).
    Q,
    /// `E` slot (`Ability2` / UE `Ability_E`, signature).
    E,
    /// `X` slot (`Ultimate` / UE `Ability_X`).
    X,
}

impl AbilitySlot {
    pub const ALL: [Self; 4] = [Self::C, Self::Q, Self::E, Self::X];

    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::C => 0,
            Self::Q => 1,
            Self::E => 2,
            Self::X => 3,
        }
    }

    #[must_use]
    pub const fn key_label(self) -> &'static str {
        match self {
            Self::C => "C",
            Self::Q => "Q",
            Self::E => "E",
            Self::X => "X",
        }
    }

    const fn remap_cqe(self, c: Self, q: Self, e: Self) -> Self {
        match self {
            Self::C => c,
            Self::Q => q,
            Self::E => e,
            Self::X => Self::X,
        }
    }

    /// Classify an Unreal Engine character ability asset path into its **true modern in-game**
    /// Valorant keybind slot (`C`, `Q`, `E`, `X`), correcting Riot's legacy UE folder/slot swaps
    /// (e.g. Sova `Ability_Q` = Recon Bolt `E`, `Ability_4` = Shock Bolt `Q`, `Ability_E` = Owl Drone `C`;
    /// Raze `Ability_4` = Paint Shells `E`, `Ability_E` = Boom Bot `C`; Sage, Brimstone, Viper,
    /// Omen, Phoenix, Cypher, KAY/O, Deadlock, etc.).
    #[must_use]
    pub fn from_ue_class_path(path: &str) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        let after_chars = lower.split_once("/characters/")?.1;
        let codename = after_chars.split('/').next().unwrap_or("");
        if codename.is_empty() || codename == "_core" || codename == "components" {
            return None;
        }
        if lower.contains("/passive/") {
            return None;
        }

        // Extract folder-level slot first (`/ability_x/`, `/ability_4/`, `/ability_q/`, `/ability_e/`)
        // BEFORE falling back to substring tokens (`_x_`, `_4_`, ...) so legacy misnamed files like
        // `/Deadeye/S0/Ability_4/Patch_Deadeye_E_Slow_Large` or `/Sprinter/S0/Ability_Q/Projectile_Sprinter_4_GroundStrike`
        // never get hijacked by the filename suffix.
        let raw_dir_slot = if lower.contains("/ability_x/") {
            Some(Self::X)
        } else if lower.contains("/ability_4/") || lower.contains("/ability_c/") {
            Some(Self::C)
        } else if lower.contains("/ability_q/") {
            Some(Self::Q)
        } else if lower.contains("/ability_e/") {
            Some(Self::E)
        } else {
            None
        };

        if raw_dir_slot == Some(Self::X) {
            return Some(Self::X);
        }

        // Per-agent ground-truth ability keybind remapping (valorant-api.com slot definitions).
        match codename {
            // Sova: Ability_4=Shock Bolt (Q), Ability_Q=Recon Bolt (E), Ability_E=Owl Drone (C)
            "hunter" => {
                if lower.contains("drone") {
                    return Some(Self::C);
                }
                if lower.contains("explosivebolt") || lower.contains("shock") {
                    return Some(Self::Q);
                }
                if lower.contains("revealbolt")
                    || lower.contains("sonar")
                    || lower.contains("recon")
                {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::Q, Self::E, Self::C));
            }
            // Raze: Ability_4=Paint Shells (E), Ability_Q=Blast Pack (Q), Ability_E=Boom Bot (C)
            "clay" => {
                if lower.contains("boomba") {
                    return Some(Self::C);
                }
                if lower.contains("satchel") {
                    return Some(Self::Q);
                }
                if lower.contains("clustergrenade")
                    || lower.contains("projectileprimary")
                    || lower.contains("projectile_primary")
                {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::E, Self::Q, Self::C));
            }
            // Sage: Ability_E=Barrier Orb (C), Ability_4=Slow Orb (Q), Ability_Q=Healing Orb (E)
            "thorne" => {
                if lower.contains("wall") {
                    return Some(Self::C);
                }
                if lower.contains("slow") {
                    return Some(Self::Q);
                }
                if lower.contains("heal") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::Q, Self::E, Self::C));
            }
            // Brimstone: Ability_SpeedStim/_E=Stim Beacon (C), Ability_Molotov/_Q=Incendiary (Q), Ability_MapTargetSmoke/_4=Sky Smoke (E)
            "sarge" => {
                if lower.contains("speedstim") || lower.contains("stim") {
                    return Some(Self::C);
                }
                if lower.contains("molotov") || lower.contains("incendiary") {
                    return Some(Self::Q);
                }
                if lower.contains("maptargetsmoke") || lower.contains("smoke") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::E, Self::Q, Self::C));
            }
            // Viper: Ability_Q=Snake Bite (C), Ability_4=Poison Cloud (Q), Ability_E=Toxic Screen (E)
            "pandemic" => {
                if lower.contains("acid") || lower.contains("molotov") {
                    return Some(Self::C);
                }
                if lower.contains("smokegrenade") {
                    return Some(Self::Q);
                }
                if lower.contains("smokescreen") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::Q, Self::C, Self::E));
            }
            // Omen: Ability_E=Shrouded Step (C), Ability_Q=Paranoia (Q), Ability_4=Dark Cover (E)
            "wraith" => {
                if lower.contains("teleport") || lower.contains("shadowstep") {
                    return Some(Self::C);
                }
                if lower.contains("nearsight") {
                    return Some(Self::Q);
                }
                if lower.contains("smoke") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::E, Self::Q, Self::C));
            }
            // Phoenix (post-rework): Ability_Q=Blaze (C), Ability_4=Hot Hands (Q), Ability_E=Curveball (E)
            "phoenix" => {
                if lower.contains("flamewall") {
                    return Some(Self::C);
                }
                if lower.contains("molotov") {
                    return Some(Self::Q);
                }
                if lower.contains("flarecurve") || lower.contains("flash") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::Q, Self::C, Self::E));
            }
            // Cypher: Riot has legacy duplicates across Ability_4/Q/E, so match semantic asset name first!
            "gumshoe" => {
                if lower.contains("tripwire") {
                    return Some(Self::C);
                }
                if lower.contains("cage") {
                    return Some(Self::Q);
                }
                if lower.contains("camera") || lower.contains("trackingdart") {
                    return Some(Self::E);
                }
            }
            // KAY/O: Ability_Q=FRAG/ment (C), Ability_4=FLASH/drive (Q), Ability_E=ZERO/point (E)
            "grenadier" => {
                if lower.contains("semtex") || lower.contains("frag") {
                    return Some(Self::C);
                }
                if lower.contains("flash") {
                    return Some(Self::Q);
                }
                if lower.contains("suppression") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::Q, Self::C, Self::E));
            }
            // Deadlock (post-10.04 rework): Ability_E=Barrier Mesh (C), Ability_Q=Sonic Sensor (Q), Ability_4=GravNet (E)
            "cable" => {
                if lower.contains("cablejam") || lower.contains("barrier") || lower.contains("wall")
                {
                    return Some(Self::C);
                }
                if lower.contains("soundsensor") || lower.contains("sensor") {
                    return Some(Self::Q);
                }
                if lower.contains("nettoss") || lower.contains("net") {
                    return Some(Self::E);
                }
                return raw_dir_slot.map(|s| s.remap_cqe(Self::E, Self::Q, Self::C));
            }
            // Astra: Gravity Well (C), Nova Pulse (Q), Nebula (E)
            "rift" => {
                if lower.contains("gravity") || lower.contains("well") {
                    return Some(Self::C);
                }
                if lower.contains("concuss") || lower.contains("nova") {
                    return Some(Self::Q);
                }
                if lower.contains("nebula") || lower.contains("smoke") {
                    return Some(Self::E);
                }
            }
            _ => {}
        }

        if let Some(slot) = raw_dir_slot {
            return Some(slot);
        }

        // Last-resort filename token match for non-standard folders.
        if lower.contains("_x_") {
            Some(Self::X)
        } else if lower.contains("_4_") || lower.contains("_c_") {
            Some(Self::C)
        } else if lower.contains("_q_") {
            Some(Self::Q)
        } else if lower.contains("_e_") {
            Some(Self::E)
        } else {
            None
        }
    }
}

/// Borrowed reference to one unpacked official Valorant ability icon alpha mask (`size × size`).
#[derive(Clone, Copy, Debug)]
pub struct AbilityIconRef {
    pub name: &'static str,
    pub size: usize,
    pub alpha: &'static [u8],
}

/// Borrowed reference to one unpacked official Valorant agent portrait (`size × size × 4` RGBA).
#[derive(Clone, Copy, Debug)]
pub struct AgentPortraitRef {
    pub size: usize,
    pub rgba: &'static [u8],
}

/// One opaque portrait pixel pre-normalized to zero-mean unit-norm RGB template weights
/// (`w = (b - mean_b) / sqrt(var_b)`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct PortraitWeightTap {
    pub tx: u8,
    pub wr: f32,
    pub wg: f32,
    pub wb: f32,
}

/// Precomputed zero-mean unit-norm representation of an agent portrait for fast ZNCC matching.
#[derive(Clone, Debug)]
pub(crate) struct PreparedAgentPortrait {
    pub size: usize,
    pub inv_n: f32,
    pub var_b: f32,
    pub row_ranges: Vec<(u16, u16)>,
    pub taps: Vec<PortraitWeightTap>,
}

impl PreparedAgentPortrait {
    pub(crate) fn from_rgba(size: usize, rgba: &[u8]) -> Option<Self> {
        if size == 0 || rgba.len() < size * size * 4 {
            return None;
        }
        let mut sum_b = 0.0_f64;
        let mut sum_bb = 0.0_f64;
        let mut opaque_count = 0_usize;
        for ty in 0..size {
            for tx in 0..size {
                let off = (ty * size + tx) * 4;
                if rgba[off + 3] < 128 {
                    continue;
                }
                for c in 0..3 {
                    let v = f64::from(rgba[off + c]);
                    sum_b += v;
                    sum_bb += v * v;
                }
                opaque_count += 1;
            }
        }
        let n = (opaque_count * 3) as f64;
        if n < 30.0 {
            return None;
        }
        let mean_b = sum_b / n;
        let var_b = (sum_bb - (sum_b * sum_b) / n).max(0.0);
        if var_b <= 1e-12 {
            return None;
        }
        let inv_std_b = 1.0 / var_b.sqrt();

        let mut row_ranges = Vec::with_capacity(size);
        let mut taps = Vec::with_capacity(opaque_count);
        for ty in 0..size {
            let start = taps.len() as u16;
            for tx in 0..size {
                let off = (ty * size + tx) * 4;
                if rgba[off + 3] < 128 {
                    continue;
                }
                taps.push(PortraitWeightTap {
                    tx: tx as u8,
                    wr: ((f64::from(rgba[off]) - mean_b) * inv_std_b) as f32,
                    wg: ((f64::from(rgba[off + 1]) - mean_b) * inv_std_b) as f32,
                    wb: ((f64::from(rgba[off + 2]) - mean_b) * inv_std_b) as f32,
                });
            }
            let end = taps.len() as u16;
            row_ranges.push((start, end));
        }
        Some(Self {
            size,
            inv_n: (1.0 / n) as f32,
            var_b: var_b as f32,
            row_ranges,
            taps,
        })
    }
}

struct AgentAtlasEntry {
    portrait: AgentPortraitRef,
    prepared_portrait: Option<PreparedAgentPortrait>,
    slots: [AbilityIconRef; 4],
}

struct ParsedAtlas {
    agents: HashMap<String, AgentAtlasEntry>,
}

static ATLAS: OnceLock<ParsedAtlas> = OnceLock::new();

fn lookup_entry(agent: &str) -> Option<&'static AgentAtlasEntry> {
    let trimmed = agent.trim();
    let agents = &atlas().agents;
    if trimmed.eq_ignore_ascii_case("kayo")
        || trimmed.eq_ignore_ascii_case("kay/o")
        || trimmed.eq_ignore_ascii_case("grenadier")
    {
        return agents.get("kay/o");
    }
    // Fast zero-allocation ASCII lowercase stack buffer (all Valorant agent names are <= 16 bytes).
    if trimmed.is_ascii() && trimmed.len() <= 32 {
        let mut buf = [0_u8; 32];
        for (dst, &src) in buf.iter_mut().zip(trimmed.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        if let Ok(key) = std::str::from_utf8(&buf[..trimmed.len()]) {
            return agents.get(key);
        }
    }
    agents.get(&canonical_key(trimmed))
}

fn canonical_key(agent: &str) -> String {
    let trimmed = agent.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "kayo" | "kay/o" | "grenadier" => "kay/o".into(),
        other => other.into(),
    }
}

fn atlas() -> &'static ParsedAtlas {
    ATLAS.get_or_init(|| parse_atlas(RAW_ATLAS))
}

fn parse_atlas(bytes: &'static [u8]) -> ParsedAtlas {
    let mut agents = HashMap::new();
    if bytes.len() < 12 || &bytes[0..8] != MAGIC {
        return ParsedAtlas { agents };
    }
    let icon_size = usize::from(bytes[8]).max(1);
    let portrait_size = usize::from(bytes[9]).max(1);
    let count = usize::from(u16::from_le_bytes([bytes[10], bytes[11]]));
    let mask_len = icon_size * icon_size;
    let portrait_len = portrait_size * portrait_size * 4;
    let mut off = 12;

    for _ in 0..count {
        if off >= bytes.len() {
            break;
        }
        let name_len = usize::from(bytes[off]);
        off += 1;
        if off + name_len + portrait_len > bytes.len() {
            break;
        }
        let agent_name = std::str::from_utf8(&bytes[off..off + name_len]).unwrap_or("");
        off += name_len;
        let portrait_rgba = &bytes[off..off + portrait_len];
        off += portrait_len;

        let mut slots = [AbilityIconRef {
            name: "",
            size: icon_size,
            alpha: &[],
        }; 4];
        let mut ok = true;
        for slot in &mut slots {
            if off >= bytes.len() {
                ok = false;
                break;
            }
            let ab_len = usize::from(bytes[off]);
            off += 1;
            if off + ab_len + mask_len > bytes.len() {
                ok = false;
                break;
            }
            let ab_name = std::str::from_utf8(&bytes[off..off + ab_len]).unwrap_or("");
            off += ab_len;
            let alpha = &bytes[off..off + mask_len];
            off += mask_len;
            *slot = AbilityIconRef {
                name: ab_name,
                size: icon_size,
                alpha,
            };
        }
        if ok && !agent_name.is_empty() {
            let prepared_portrait = PreparedAgentPortrait::from_rgba(portrait_size, portrait_rgba);
            agents.insert(
                canonical_key(agent_name),
                AgentAtlasEntry {
                    portrait: AgentPortraitRef {
                        size: portrait_size,
                        rgba: portrait_rgba,
                    },
                    prepared_portrait,
                    slots,
                },
            );
        }
    }

    ParsedAtlas { agents }
}

/// Look up the official Valorant agent portrait (`20×20` RGBA `displayIcon`) for `agent`.
#[must_use]
pub fn lookup_agent_portrait(agent: &str) -> Option<AgentPortraitRef> {
    lookup_entry(agent).map(|e| e.portrait)
}

/// Look up the pre-normalized zero-mean unit-norm agent portrait for fast assist ZNCC matching.
#[must_use]
pub(crate) fn lookup_prepared_agent_portrait(
    agent: &str,
) -> Option<&'static PreparedAgentPortrait> {
    lookup_entry(agent)?.prepared_portrait.as_ref()
}

/// Look up the official Valorant skill icon (`28×28` alpha mask) for `(agent, slot)`.
#[must_use]
pub fn lookup_ability_icon(agent: &str, slot: AbilitySlot) -> Option<AbilityIconRef> {
    lookup_entry(agent).map(|e| e.slots[slot.index()])
}

/// Look up all 4 official Valorant skill icons (`[C, Q, E, X]`) for `agent`.
#[must_use]
pub fn lookup_agent_icons(agent: &str) -> Option<[AbilityIconRef; 4]> {
    lookup_entry(agent).map(|e| e.slots)
}

/// Official Valorant display name for `(agent, slot)` (falls back to `"C"`/`"Q"`/`"E"`/`"X"`).
#[must_use]
pub fn ability_display_name(agent: &str, slot: AbilitySlot) -> &'static str {
    lookup_ability_icon(agent, slot)
        .filter(|i| !i.name.is_empty())
        .map_or(slot.key_label(), |i| i.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_atlas_contains_all_core_and_recent_agents() {
        let count = atlas().agents.len();
        assert!(count >= 27, "expected >= 27 agents in atlas, got {count}");
        for agent in [
            "Yoru", "Clove", "Waylay", "Jett", "Sova", "Chamber", "KAY/O", "Tejo",
        ] {
            let portrait = lookup_agent_portrait(agent)
                .unwrap_or_else(|| panic!("missing portrait for {agent}"));
            assert_eq!(portrait.size, 20);
            assert_eq!(portrait.rgba.len(), 20 * 20 * 4);
            assert!(
                portrait
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 200),
                "empty portrait alpha for {agent}"
            );
            for slot in AbilitySlot::ALL {
                let icon = lookup_ability_icon(agent, slot)
                    .unwrap_or_else(|| panic!("missing icon for {agent} {slot:?}"));
                assert_eq!(icon.size, 28);
                assert_eq!(icon.alpha.len(), 28 * 28);
                assert!(
                    icon.alpha.iter().any(|&v| v > 128),
                    "empty icon alpha for {agent} {slot:?}"
                );
            }
        }
        assert!(ability_display_name("Yoru", AbilitySlot::Q).eq_ignore_ascii_case("Blindside"));
        assert!(ability_display_name("Yoru", AbilitySlot::E).eq_ignore_ascii_case("Gatecrash"));
        assert!(ability_display_name("Clove", AbilitySlot::E).eq_ignore_ascii_case("Ruse"));
        assert!(ability_display_name("Sova", AbilitySlot::C).eq_ignore_ascii_case("Owl Drone"));
        assert!(ability_display_name("Sova", AbilitySlot::Q).eq_ignore_ascii_case("Shock Bolt"));
        assert!(ability_display_name("Sova", AbilitySlot::E).eq_ignore_ascii_case("Recon Bolt"));
    }

    #[test]
    fn maps_swapped_ue_ability_folders_to_true_valorant_slots() {
        // Sova (`Hunter`) has all three C/Q/E folders rotated in UE:
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Hunter/S0/Ability_Q/Projectile_Hunter_Q_RevealBolt.Projectile_Hunter_Q_RevealBolt_C"
            ),
            Some(AbilitySlot::E)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Hunter/S0/Ability_4/Projectile_Hunter_4_ExplosiveBolt.Projectile_Hunter_4_ExplosiveBolt_C"
            ),
            Some(AbilitySlot::Q)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Hunter/S0/Ability_E/Drone/Pawn_Hunter_E_Drone.Pawn_Hunter_E_Drone_C"
            ),
            Some(AbilitySlot::C)
        );
        // Raze (`Clay`): 4=Paint Shells (E), E=Boom Bot (C), Q=Blast Pack (Q)
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Clay/S0/Ability_4/Ability_Clay_4_ClusterGrenade.Ability_Clay_4_ClusterGrenade_C"
            ),
            Some(AbilitySlot::E)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Clay/S0/Ability_E/Ability_Clay_E_Boomba.Ability_Clay_E_Boomba_C"
            ),
            Some(AbilitySlot::C)
        );
        // Sage (`Thorne`): E=Barrier Orb (C), 4=Slow Orb (Q)
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Thorne/S0/Ability_E/GameObject_Thorne_E_Wall_Segment_Fortifying.GameObject_Thorne_E_Wall_Segment_Fortifying_C"
            ),
            Some(AbilitySlot::C)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Thorne/S0/Ability_4/Projectile_Thorne_4_SlowFIeld_Production.Projectile_Thorne_4_SlowFIeld_Production_C"
            ),
            Some(AbilitySlot::Q)
        );
        // Chamber (`Deadeye`): directory `/Ability_4/` wins over legacy `_E_` in filename
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Deadeye/S0/Ability_4/Patch_Deadeye_E_Slow_Large.Patch_Deadeye_E_Slow_Large_C"
            ),
            Some(AbilitySlot::C)
        );
        // Neon (`Sprinter`): directory `/Ability_Q/` wins over legacy `_4_` in filename
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Sprinter/S0/Ability_Q/Projectile_Sprinter_4_GroundStrike.Projectile_Sprinter_4_GroundStrike_C"
            ),
            Some(AbilitySlot::Q)
        );
        // Brimstone (`Sarge`), Viper (`Pandemic`), Omen (`Wraith`), Phoenix, KAY/O, Deadlock:
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Sarge/S0/Ability_MapTargetSmoke/Ability_Sarge_4_MapTargetSmoke_Production.Ability_Sarge_4_MapTargetSmoke_Production_C"
            ),
            Some(AbilitySlot::E)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Pandemic/S0/Ability_Q/Projectile_Pandemic_Q_AcidGrenade.Projectile_Pandemic_Q_AcidGrenade_C"
            ),
            Some(AbilitySlot::C)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Wraith/S0/Ability_4/Ability_Wraith_4_Smoke.Ability_Wraith_4_Smoke_C"
            ),
            Some(AbilitySlot::E)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Phoenix/S0/Ability_Q/Production/Projectile_Phoenix_Q_FlameWall_ThroughWall.Projectile_Phoenix_Q_FlameWall_ThroughWall_C"
            ),
            Some(AbilitySlot::C)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Grenadier/S0/Ability_4/Projectile_C_Grenadier_Flash.Projectile_C_Grenadier_Flash_C"
            ),
            Some(AbilitySlot::Q)
        );
        assert_eq!(
            AbilitySlot::from_ue_class_path(
                "/Game/Characters/Cable/S0/Ability_4/Projectile_Cable_4_NetToss.Projectile_Cable_4_NetToss_C"
            ),
            Some(AbilitySlot::E)
        );
    }
}
