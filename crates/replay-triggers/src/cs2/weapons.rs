//! Counter-Strike 2 weapon movement-accuracy physics (Jeff's 34% velocity model in Source 2
//! Hammer units/sec `u/s`), plus clean display formatters for CS2 maps and game modes.

use crate::WeaponCategory;

/// Valve / CS2 standing movement accuracy cutoff: horizontal speed `<= 34%` of the active
/// weapon's max running speed (also equal to CS2's crouched movement speed fraction).
pub const CS2_ACCURACY_SPEED_FRACTION: f32 = 0.34;

/// Movement & accuracy parameters for one CS2 weapon (Source 2 Hammer units/sec `u/s`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cs2WeaponSpec {
    pub display_name: &'static str,
    pub category: WeaponCategory,
    /// Full standing run speed with this weapon equipped (`u/s`, knife = `250.0 u/s`).
    pub max_run_us: f32,
    /// Optional reduced movement speed while scoped (`AWP` = `100 u/s`, `AUG`/`SG 553` = `150 u/s`).
    pub scoped_run_us: Option<f32>,
    /// True for precision rifles, snipers, and sidearms tracked in the primary COPE accuracy ratio.
    pub is_cope_tracked: bool,
}

impl Cs2WeaponSpec {
    #[must_use]
    pub const fn unknown() -> Self {
        Self {
            display_name: "Unknown",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 225.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        }
    }

    /// Active max movement speed (`u/s`) accounting for scoped speed reduction when `scoped` is true.
    #[must_use]
    pub const fn active_max_speed_us(self, scoped: bool) -> f32 {
        if scoped {
            match self.scoped_run_us {
                Some(s) => s,
                None => self.max_run_us,
            }
        } else {
            self.max_run_us
        }
    }

    /// Jeff's / Valve's 34% accurate velocity ceiling (`u/s`) for this weapon and scope state.
    #[must_use]
    pub fn accuracy_threshold_us(self, scoped: bool) -> f32 {
        self.active_max_speed_us(scoped) * CS2_ACCURACY_SPEED_FRACTION
    }
}

/// Normalize a CS2 weapon name from either GSI (`"weapon_ak47"`, `"weapon_knife_karambit"`)
/// or Source 2 demo events (`"ak47"`, `"m4a1_silencer"`, `"usp_silencer"`) into its [`Cs2WeaponSpec`].
#[must_use]
pub fn classify_cs2_weapon(raw: &str) -> Cs2WeaponSpec {
    let low = raw.trim().to_ascii_lowercase();
    let short = low.strip_prefix("weapon_").unwrap_or(low.as_str());

    // Precision Rifles (primary COPE targets)
    match short {
        "ak47" => Cs2WeaponSpec {
            display_name: "AK-47",
            category: WeaponCategory::Rifle,
            max_run_us: 215.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "m4a1" | "m4a4" => Cs2WeaponSpec {
            display_name: "M4A4",
            category: WeaponCategory::Rifle,
            max_run_us: 225.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "m4a1_silencer" | "m4a1_silencer_off" => Cs2WeaponSpec {
            display_name: "M4A1-S",
            category: WeaponCategory::Rifle,
            max_run_us: 225.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "galilar" | "galil" => Cs2WeaponSpec {
            display_name: "Galil AR",
            category: WeaponCategory::Rifle,
            max_run_us: 215.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "famas" => Cs2WeaponSpec {
            display_name: "FAMAS",
            category: WeaponCategory::Rifle,
            max_run_us: 220.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "aug" => Cs2WeaponSpec {
            display_name: "AUG",
            category: WeaponCategory::Rifle,
            max_run_us: 220.0,
            scoped_run_us: Some(150.0),
            is_cope_tracked: true,
        },
        "sg556" | "sg553" => Cs2WeaponSpec {
            display_name: "SG 553",
            category: WeaponCategory::Rifle,
            max_run_us: 210.0,
            scoped_run_us: Some(150.0),
            is_cope_tracked: true,
        },

        // Snipers
        "awp" => Cs2WeaponSpec {
            display_name: "AWP",
            category: WeaponCategory::Sniper,
            max_run_us: 200.0,
            scoped_run_us: Some(100.0),
            is_cope_tracked: true,
        },
        "ssg08" => Cs2WeaponSpec {
            display_name: "SSG 08",
            category: WeaponCategory::Sniper,
            max_run_us: 230.0,
            scoped_run_us: Some(230.0),
            is_cope_tracked: true,
        },
        "scar20" => Cs2WeaponSpec {
            display_name: "SCAR-20",
            category: WeaponCategory::Sniper,
            max_run_us: 215.0,
            scoped_run_us: Some(120.0),
            is_cope_tracked: true,
        },
        "g3sg1" => Cs2WeaponSpec {
            display_name: "G3SG1",
            category: WeaponCategory::Sniper,
            max_run_us: 215.0,
            scoped_run_us: Some(120.0),
            is_cope_tracked: true,
        },

        // Sidearms
        "deagle" => Cs2WeaponSpec {
            display_name: "Desert Eagle",
            category: WeaponCategory::Pistol,
            max_run_us: 230.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "usp_silencer" | "usp_silencer_off" => Cs2WeaponSpec {
            display_name: "USP-S",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "hkp2000" => Cs2WeaponSpec {
            display_name: "P2000",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "glock" => Cs2WeaponSpec {
            display_name: "Glock-18",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "p250" => Cs2WeaponSpec {
            display_name: "P250",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "fiveseven" => Cs2WeaponSpec {
            display_name: "Five-SeveN",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "cz75a" => Cs2WeaponSpec {
            display_name: "CZ75-Auto",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "revolver" => Cs2WeaponSpec {
            display_name: "R8 Revolver",
            category: WeaponCategory::Pistol,
            max_run_us: 220.0,
            scoped_run_us: None,
            is_cope_tracked: true,
        },
        "tec9" => Cs2WeaponSpec {
            display_name: "Tec-9",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "elite" => Cs2WeaponSpec {
            display_name: "Dual Berettas",
            category: WeaponCategory::Pistol,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },

        // SMGs (run-and-gun weapons: recorded in timeline, excluded from precision COPE ratio)
        "mp9" => Cs2WeaponSpec {
            display_name: "MP9",
            category: WeaponCategory::Smg,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "mac10" => Cs2WeaponSpec {
            display_name: "MAC-10",
            category: WeaponCategory::Smg,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "mp7" => Cs2WeaponSpec {
            display_name: "MP7",
            category: WeaponCategory::Smg,
            max_run_us: 220.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "mp5sd" => Cs2WeaponSpec {
            display_name: "MP5-SD",
            category: WeaponCategory::Smg,
            max_run_us: 235.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "ump45" => Cs2WeaponSpec {
            display_name: "UMP-45",
            category: WeaponCategory::Smg,
            max_run_us: 230.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "p90" => Cs2WeaponSpec {
            display_name: "P90",
            category: WeaponCategory::Smg,
            max_run_us: 230.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "bizon" => Cs2WeaponSpec {
            display_name: "PP-Bizon",
            category: WeaponCategory::Smg,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },

        // Shotguns & Heavy LMGs
        "nova" => Cs2WeaponSpec {
            display_name: "Nova",
            category: WeaponCategory::Shotgun,
            max_run_us: 220.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "xm1014" => Cs2WeaponSpec {
            display_name: "XM1014",
            category: WeaponCategory::Shotgun,
            max_run_us: 215.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "mag7" => Cs2WeaponSpec {
            display_name: "MAG-7",
            category: WeaponCategory::Shotgun,
            max_run_us: 225.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "sawedoff" => Cs2WeaponSpec {
            display_name: "Sawed-Off",
            category: WeaponCategory::Shotgun,
            max_run_us: 210.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "m249" => Cs2WeaponSpec {
            display_name: "M249",
            category: WeaponCategory::Heavy,
            max_run_us: 195.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "negev" => Cs2WeaponSpec {
            display_name: "Negev",
            category: WeaponCategory::Heavy,
            max_run_us: 150.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },

        // Equipment / Melee / Utility
        "taser" => Cs2WeaponSpec {
            display_name: "Zeus x27",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 240.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "hegrenade" => Cs2WeaponSpec {
            display_name: "HE Grenade",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 245.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "molotov" | "incgrenade" | "incendiary" | "inferno" => Cs2WeaponSpec {
            display_name: "Molotov",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 245.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "flashbang" => Cs2WeaponSpec {
            display_name: "Flashbang",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 245.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "smokegrenade" => Cs2WeaponSpec {
            display_name: "Smoke",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 245.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        "decoy" => Cs2WeaponSpec {
            display_name: "Decoy",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 245.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        other if other.contains("knife") || other.contains("bayonet") => Cs2WeaponSpec {
            display_name: "Knife",
            category: WeaponCategory::MeleeOrUtility,
            max_run_us: 250.0,
            scoped_run_us: None,
            is_cope_tracked: false,
        },
        _ => Cs2WeaponSpec::unknown(),
    }
}

/// Map a CS2 level identifier (e.g., `"de_mirage"`, `"de_dust2"`, `"workshop/123/de_cache"`)
/// into a clean human-readable map name.
#[must_use]
pub fn format_cs2_map_name(raw: &str) -> String {
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let low = tail.to_ascii_lowercase();
    match low.as_str() {
        "de_mirage" => "Mirage".into(),
        "de_inferno" => "Inferno".into(),
        "de_dust2" => "Dust II".into(),
        "de_nuke" => "Nuke".into(),
        "de_ancient" => "Ancient".into(),
        "de_anubis" => "Anubis".into(),
        "de_overpass" => "Overpass".into(),
        "de_vertigo" => "Vertigo".into(),
        "de_train" => "Train".into(),
        "de_cache" => "Cache".into(),
        "de_cobblestone" | "de_cbble" => "Cobblestone".into(),
        "de_mills" => "Mills".into(),
        "de_thera" => "Thera".into(),
        "de_basalt" => "Basalt".into(),
        "de_edin" => "Edin".into(),
        "de_palais" => "Palais".into(),
        "de_whistle" => "Whistle".into(),
        "cs_office" => "Office".into(),
        "cs_italy" => "Italy".into(),
        "ar_baggage" => "Baggage".into(),
        "ar_shoots" => "Shoots".into(),
        "ar_pool_day" => "Pool Day".into(),
        "" => "Unknown Map".into(),
        _ => {
            let stripped = low
                .strip_prefix("de_")
                .or_else(|| low.strip_prefix("cs_"))
                .or_else(|| low.strip_prefix("ar_"))
                .or_else(|| low.strip_prefix("gd_"))
                .unwrap_or(&low);
            stripped
                .split('_')
                .filter(|part| !part.is_empty())
                .map(|part| {
                    let mut chars = part.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                        None => String::new(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        }
    }
}

/// Format a CS2 GSI `map.mode` identifier into a clean UI badge label.
#[must_use]
pub fn format_cs2_mode_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "competitive" => "Competitive".into(),
        "scrimcomp2v2" => "Wingman".into(),
        "casual" => "Casual".into(),
        "deathmatch" => "Deathmatch".into(),
        "gungameprogressive" => "Arms Race".into(),
        "gungametrbomb" => "Demolition".into(),
        "custom" => "Custom".into(),
        "" => "Match".into(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Match".into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cs2_weapons_follow_jeffs_34_percent_velocity_model() {
        let ak = classify_cs2_weapon("weapon_ak47");
        assert_eq!(ak.display_name, "AK-47");
        assert!(ak.is_cope_tracked);
        assert!((ak.accuracy_threshold_us(false) - 73.1).abs() < 0.05);

        let m4s = classify_cs2_weapon("m4a1_silencer");
        assert_eq!(m4s.display_name, "M4A1-S");
        assert!(m4s.is_cope_tracked);
        assert!((m4s.accuracy_threshold_us(false) - 76.5).abs() < 0.05);

        let awp = classify_cs2_weapon("awp");
        assert_eq!(awp.display_name, "AWP");
        assert!(awp.is_cope_tracked);
        assert!((awp.accuracy_threshold_us(false) - 68.0).abs() < 0.05);
        assert!((awp.accuracy_threshold_us(true) - 34.0).abs() < 0.05);

        let deagle = classify_cs2_weapon("weapon_deagle");
        assert!((deagle.accuracy_threshold_us(false) - 78.2).abs() < 0.05);

        let mp9 = classify_cs2_weapon("mp9");
        assert!(!mp9.is_cope_tracked);
        assert_eq!(mp9.category, WeaponCategory::Smg);

        let knife = classify_cs2_weapon("weapon_knife_karambit");
        assert_eq!(knife.display_name, "Knife");
        assert_eq!(knife.category, WeaponCategory::MeleeOrUtility);
    }

    #[test]
    fn formats_cs2_maps_and_modes_cleanly() {
        assert_eq!(format_cs2_map_name("de_mirage"), "Mirage");
        assert_eq!(format_cs2_map_name("de_dust2"), "Dust II");
        assert_eq!(format_cs2_map_name("workshop/3070244462/de_cache"), "Cache");
        assert_eq!(format_cs2_map_name("de_golden_gate"), "Golden Gate");
        assert_eq!(format_cs2_mode_name("scrimcomp2v2"), "Wingman");
        assert_eq!(format_cs2_mode_name("competitive"), "Competitive");
        assert_eq!(format_cs2_mode_name("deathmatch"), "Deathmatch");
    }
}
