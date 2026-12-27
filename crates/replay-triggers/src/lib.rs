//! Zero-injection game auto-clip triggers for Wisp (`GPL-3.0-only`, 100% pure crates.io deps).
//!
//! Contains strictly lightweight live trigger adapters — zero `.vrf`/`.dem` replay parsers,
//! zero DLL injection, zero process memory reads, and zero synthetic input:
//! - [`cs2`]: Official Valve Game State Integration (GSI) localhost HTTP JSON receiver.
//! - [`valorant`]: Passive GPU killfeed ROI inspection + read-only log context tailer.

use serde::{Deserialize, Serialize};

pub mod cs2;
pub mod valorant;

/// Broad weapon category used by trigger & display classifiers.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum WeaponCategory {
    Rifle,
    Sniper,
    Pistol,
    Smg,
    Shotgun,
    Heavy,
    AbilityWeapon,
    MeleeOrUtility,
}
