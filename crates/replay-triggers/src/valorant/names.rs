//! Display name mappers for Valorant agent and map codenames observed in read-only session logs.

/// Map a Valorant agent internal codename or class path into its display name.
#[must_use]
pub fn agent_name_from_class(class_path: &str) -> String {
    let tail = class_path
        .rsplit('.')
        .next()
        .unwrap_or(class_path)
        .trim_end_matches("_PC_C");
    match tail.to_ascii_lowercase().as_str() {
        "hunter" => "Sova".into(),
        "wushu" => "Jett".into(),
        "vampire" => "Reyna".into(),
        "smonk" => "Clove".into(),
        "deadeye" => "Chamber".into(),
        "killjoy" => "Killjoy".into(),
        "clay" => "Raze".into(),
        "pandemic" => "Viper".into(),
        "phoenix" => "Phoenix".into(),
        "breach" => "Breach".into(),
        "thorne" => "Sage".into(),
        "wraith" => "Omen".into(),
        "gumshoe" => "Cypher".into(),
        "sarge" => "Brimstone".into(),
        "guide" => "Skye".into(),
        "stealth" => "Yoru".into(),
        "rift" => "Astra".into(),
        "grenadier" => "KAY/O".into(),
        "sprinter" => "Neon".into(),
        "bountyhunter" => "Fade".into(),
        "mage" => "Harbor".into(),
        "aggrobot" => "Gekko".into(),
        "cable" => "Deadlock".into(),
        "sequoia" => "Iso".into(),
        "nox" => "Vyse".into(),
        "cashew" => "Tejo".into(),
        "terra" => "Waylay".into(),
        "pine" => "Veto".into(),
        "iris" => "Miks".into(),
        "paprika" | "hush" => "Hush".into(),
        other if !other.is_empty() => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Agent".into(),
            }
        }
        _ => "Agent".into(),
    }
}

/// Map a Valorant internal level codename/path into its display name.
#[must_use]
pub fn map_name_from_level(level_path: &str) -> String {
    let codename = level_path.rsplit('/').next().unwrap_or(level_path);
    match codename.to_ascii_lowercase().as_str() {
        "triad" => "Haven".into(),
        "ascent" => "Ascent".into(),
        "bonsai" => "Split".into(),
        "duality" => "Bind".into(),
        "port" => "Icebox".into(),
        "foxtrot" => "Breeze".into(),
        "canyon" => "Fracture".into(),
        "pitt" => "Pearl".into(),
        "jam" => "Lotus".into(),
        "juliett" => "Sunset".into(),
        "infinity" => "Abyss".into(),
        "rook" => "Corrode".into(),
        "plummet" => "Summit".into(),
        "hurm_alley" => "District".into(),
        "hurm_yard" => "Piazza".into(),
        "hurm_bowl" => "Kasbah".into(),
        "hurm_helix" => "Drift".into(),
        "hurm_highlands" => "Glitch".into(),
        "poveglia" => "The Range".into(),
        other if !other.is_empty() => other.to_string(),
        _ => "Unknown Map".into(),
    }
}
