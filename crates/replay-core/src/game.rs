//! Well-known game identity detection from captured process names and clip names.
//!
//! Detection is deliberately conservative for executables and more permissive for clip
//! filenames. It uses stable process names only, so it never inspects game memory or injects
//! into a game process.

/// A well-known game and the executable aliases commonly used by its Windows builds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GameDefinition {
    title: &'static str,
    executables: &'static [&'static str],
    filename_tokens: &'static [&'static str],
}

const GAMES: &[GameDefinition] = &[
    GameDefinition {
        title: "Valorant",
        executables: &["valorant-win64-shipping.exe", "valorant.exe"],
        filename_tokens: &["valorant"],
    },
    GameDefinition {
        title: "CS2",
        executables: &["cs2.exe"],
        filename_tokens: &["cs2", "counter-strike-2", "counterstrike2"],
    },
    GameDefinition {
        title: "CS:GO",
        executables: &["csgo.exe"],
        filename_tokens: &[
            "csgo",
            "counter-strike-global-offensive",
            "counterstrikeglobaloffensive",
        ],
    },
    GameDefinition {
        title: "Apex Legends",
        executables: &["r5apex.exe", "r5apex_dx12.exe"],
        filename_tokens: &["apex", "r5apex"],
    },
    GameDefinition {
        title: "Minecraft",
        executables: &[
            "minecraft.exe",
            "minecraft.windows.exe",
            "javaw.exe",
            "java.exe",
        ],
        filename_tokens: &["minecraft"],
    },
    GameDefinition {
        title: "Fortnite",
        executables: &[
            "fortniteclient-win64-shipping.exe",
            "fortniteclient-win64-shipping_eac_eos.exe",
        ],
        filename_tokens: &["fortnite"],
    },
    GameDefinition {
        title: "Overwatch 2",
        executables: &["overwatch.exe", "overwatchlauncher.exe"],
        filename_tokens: &["overwatch"],
    },
    GameDefinition {
        title: "League of Legends",
        executables: &["league of legends.exe", "leagueclient.exe"],
        filename_tokens: &["league-of-legends", "leagueoflegends", "lol"],
    },
    GameDefinition {
        title: "Dota 2",
        executables: &["dota2.exe"],
        filename_tokens: &["dota2", "dota-2"],
    },
    GameDefinition {
        title: "Call of Duty",
        executables: &[
            "cod.exe",
            "codhq.exe",
            "modernwarfare.exe",
            "modernwarfarelauncher.exe",
        ],
        filename_tokens: &["call-of-duty", "callofduty", "cod"],
    },
    GameDefinition {
        title: "Rainbow Six Siege",
        executables: &["rainbowsix.exe", "rainbowsix_vulkan.exe"],
        filename_tokens: &["rainbow-six", "rainbowsix", "r6siege"],
    },
    GameDefinition {
        title: "PUBG: Battlegrounds",
        executables: &["tslgame.exe"],
        filename_tokens: &["pubg", "tslgame"],
    },
    GameDefinition {
        title: "Rocket League",
        executables: &["rocketleague.exe"],
        filename_tokens: &["rocket-league", "rocketleague"],
    },
    GameDefinition {
        title: "Destiny 2",
        executables: &["destiny2.exe"],
        filename_tokens: &["destiny-2", "destiny2"],
    },
    GameDefinition {
        title: "Deadlock",
        executables: &["deadlock.exe"],
        filename_tokens: &["deadlock"],
    },
    GameDefinition {
        title: "Elden Ring",
        executables: &["eldenring.exe"],
        filename_tokens: &["elden-ring", "eldenring"],
    },
    GameDefinition {
        title: "Grand Theft Auto V",
        executables: &["gta5.exe", "gta5enhanced.exe"],
        filename_tokens: &["gta-v", "gtav", "gta5"],
    },
    GameDefinition {
        title: "Roblox",
        executables: &["robloxplayerbeta.exe", "robloxplayer.exe"],
        filename_tokens: &["roblox"],
    },
    GameDefinition {
        title: "Rust",
        executables: &["rustclient.exe"],
        filename_tokens: &["rust"],
    },
    GameDefinition {
        title: "Terraria",
        executables: &["terraria.exe"],
        filename_tokens: &["terraria"],
    },
    GameDefinition {
        title: "Among Us",
        executables: &["among us.exe", "amongus.exe"],
        filename_tokens: &["among-us", "amongus"],
    },
    GameDefinition {
        title: "Helldivers 2",
        executables: &["helldivers2.exe"],
        filename_tokens: &["helldivers-2", "helldivers2"],
    },
    GameDefinition {
        title: "The Finals",
        executables: &["discovery.exe"],
        filename_tokens: &["the-finals", "thefinals"],
    },
    GameDefinition {
        title: "Warframe",
        executables: &["warframe.x64.exe", "warframe.exe"],
        filename_tokens: &["warframe"],
    },
    GameDefinition {
        title: "Escape from Tarkov",
        executables: &["escapefromtarkov.exe"],
        filename_tokens: &["escape-from-tarkov", "escapefromtarkov", "tarkov"],
    },
    GameDefinition {
        title: "DayZ",
        executables: &["dayz_x64.exe", "dayz.exe"],
        filename_tokens: &["dayz"],
    },
    GameDefinition {
        title: "Arma 3",
        executables: &["arma3_x64.exe", "arma3.exe"],
        filename_tokens: &["arma-3", "arma3"],
    },
    GameDefinition {
        title: "Genshin Impact",
        executables: &["genshinimpact.exe"],
        filename_tokens: &["genshin-impact", "genshinimpact"],
    },
    GameDefinition {
        title: "Honkai: Star Rail",
        executables: &["starrail.exe"],
        filename_tokens: &["honkai-star-rail", "starrail"],
    },
    GameDefinition {
        title: "Zenless Zone Zero",
        executables: &["zenlesszonezero.exe"],
        filename_tokens: &["zenless-zone-zero", "zenlesszonezero"],
    },
    GameDefinition {
        title: "Baldur's Gate 3",
        executables: &["bg3.exe", "bg3_dx11.exe"],
        filename_tokens: &["baldurs-gate-3", "baldursgate3", "bg3"],
    },
    GameDefinition {
        title: "Path of Exile",
        executables: &[
            "pathofexilesteam.exe",
            "pathofexile_x64steam.exe",
            "pathofexile.exe",
        ],
        filename_tokens: &["path-of-exile", "pathofexile"],
    },
    GameDefinition {
        title: "Diablo IV",
        executables: &["diablo iv.exe", "diabloiv.exe"],
        filename_tokens: &["diablo-iv", "diabloiv"],
    },
];

fn normalized_basename(value: &str) -> &str {
    value
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(value)
        .trim()
}

/// Return the friendly title for a known game executable basename.
#[must_use]
pub fn detect_game_from_executable(executable: &str) -> Option<&'static str> {
    let base = normalized_basename(executable);
    GAMES
        .iter()
        .find(|game| {
            game.executables
                .iter()
                .any(|exe| exe.eq_ignore_ascii_case(base))
        })
        .map(|game| game.title)
}

#[inline]
const fn alnum_bit(b: u8) -> u64 {
    match b {
        b'a'..=b'z' => 1_u64 << (b - b'a'),
        b'0'..=b'9' => 1_u64 << (26 + (b - b'0')),
        _ => 0,
    }
}

#[inline]
fn token_matches_norm(norm_slice: &[u8], token: &[u8]) -> bool {
    if norm_slice.len() != token.len() {
        return false;
    }
    norm_slice.iter().zip(token.iter()).all(|(&nb, &tb)| {
        let expected = match tb {
            b'_' | b' ' => b'-',
            other => other.to_ascii_lowercase(),
        };
        nb == expected
    })
}

fn contains_delimited_token(norm: &[u8], token: &[u8]) -> bool {
    let tlen = token.len();
    if tlen == 0 || norm.len() < tlen + 2 {
        return false;
    }
    let first = match token[0] {
        b'_' | b' ' => b'-',
        other => other.to_ascii_lowercase(),
    };
    let last_start = norm.len() - tlen - 1;
    let mut i = 1;
    while i <= last_start {
        if norm[i] == first
            && norm[i - 1] == b'-'
            && norm[i + tlen] == b'-'
            && token_matches_norm(&norm[i..i + tlen], token)
        {
            return true;
        }
        i += 1;
    }
    false
}

fn detect_game_in_normalized(norm: &[u8], start_mask: u64) -> Option<&'static str> {
    GAMES
        .iter()
        .find(|game| {
            game.filename_tokens.iter().any(|token| {
                let bytes = token.as_bytes();
                let first_bit = bytes
                    .first()
                    .map_or(0, |&b| alnum_bit(b.to_ascii_lowercase()));
                if first_bit != 0 && (start_mask & first_bit) == 0 {
                    return false;
                }
                contains_delimited_token(norm, bytes)
            })
        })
        .map(|game| game.title)
}

/// Return the friendly title when a clip filename contains a known game token.
#[must_use]
pub fn detect_game_from_text(text: &str) -> Option<&'static str> {
    const STACK_CAP: usize = 256;
    let max_needed = text.len().saturating_add(2);
    let mut start_mask = 0_u64;

    if max_needed <= STACK_CAP {
        let mut buf = [0_u8; STACK_CAP];
        buf[0] = b'-';
        let mut len = 1_usize;
        let mut prev_dash = true;
        for ch in text.chars() {
            let b = if ch.is_ascii_alphanumeric() {
                (ch as u8).to_ascii_lowercase()
            } else {
                b'-'
            };
            if prev_dash && b != b'-' {
                start_mask |= alnum_bit(b);
            }
            prev_dash = b == b'-';
            buf[len] = b;
            len += 1;
        }
        buf[len] = b'-';
        len += 1;
        detect_game_in_normalized(&buf[..len], start_mask)
    } else {
        let mut buf = Vec::with_capacity(max_needed);
        buf.push(b'-');
        let mut prev_dash = true;
        for ch in text.chars() {
            let b = if ch.is_ascii_alphanumeric() {
                (ch as u8).to_ascii_lowercase()
            } else {
                b'-'
            };
            if prev_dash && b != b'-' {
                start_mask |= alnum_bit(b);
            }
            prev_dash = b == b'-';
            buf.push(b);
        }
        buf.push(b'-');
        detect_game_in_normalized(&buf, start_mask)
    }
}

/// Return all friendly names in the built-in catalog in display order.
pub fn well_known_game_names() -> impl Iterator<Item = &'static str> {
    GAMES.iter().map(|game| game.title)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect_game_from_text_reference(text: &str) -> Option<&'static str> {
        let normalized = format!(
            "-{}-",
            text.to_ascii_lowercase()
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                .collect::<String>()
        );
        GAMES
            .iter()
            .find(|game| {
                game.filename_tokens.iter().any(|token| {
                    let token = token.replace(['_', ' '], "-");
                    normalized.contains(&format!("-{token}-"))
                })
            })
            .map(|game| game.title)
    }

    #[test]
    fn detects_common_process_aliases() {
        assert_eq!(
            detect_game_from_executable("R5APEX_dx12.exe"),
            Some("Apex Legends")
        );
        assert_eq!(
            detect_game_from_executable(r"C:\Games\csgo.exe"),
            Some("CS:GO")
        );
        assert_eq!(detect_game_from_executable("unknown.exe"), None);
    }

    #[test]
    fn detects_game_tokens_in_clip_names() {
        assert_eq!(
            detect_game_from_text("wisp_20261229_minecraft.mp4"),
            Some("Minecraft")
        );
        assert_eq!(
            detect_game_from_text("wisp_20261229_counter-strike-2.mp4"),
            Some("CS2")
        );
        assert_eq!(detect_game_from_text("wisp_20261229_long_clip.mp4"), None);
        assert_eq!(detect_game_from_text("wisp_20261229_manual.mp4"), None);
    }

    #[test]
    fn detect_game_from_text_matches_all_33_games_and_reference_parity() {
        assert_eq!(GAMES.len(), 33);
        for game in GAMES {
            for token in game.filename_tokens {
                let cases = [
                    format!("wisp_20261229_{token}.mp4"),
                    format!("WISP_20261229_{}.MP4", token.to_ascii_uppercase()),
                    format!("clip {} highlight.mp4", token.replace('-', "_")),
                    format!("日本語_{token}_クリップ.mp4"),
                    format!("{}_{token}.mp4", "a".repeat(280)),
                    format!("prefix{token}suffix.mp4"),
                ];
                for sample in cases {
                    assert_eq!(
                        detect_game_from_text(&sample),
                        detect_game_from_text_reference(&sample),
                        "mismatch for game={} token={} sample={sample}",
                        game.title,
                        token
                    );
                }
            }
        }
        for sample in [
            "",
            "---",
            "wisp_20261229_120000_manual.mp4",
            "wisp_valorant_cs2.mp4",
            "diablo_iv_nightmare.mp4",
            "path.of.exile.boss.mp4",
        ] {
            assert_eq!(
                detect_game_from_text(sample),
                detect_game_from_text_reference(sample),
                "mismatch for sample={sample}"
            );
        }
    }
}
