//! Official Valve Counter-Strike 2 Game State Integration (GSI) auto-clip trigger receiver.

pub mod gsi;
pub mod server;
pub mod steam;
pub mod weapons;

pub use gsi::{Cs2AutoClipDirective, Cs2GsiTracker, Cs2LiveContext, GsiPayload};
pub use server::{Cs2GsiServer, Cs2QpcClock};
pub use steam::{
    GSI_CFG_FILENAME, GsiCfgSyncOutcome, discover_cs2_install_dir, discover_steam_roots,
    ensure_gsi_cfg, generate_csprng_token, parse_library_folders_vdf, remove_gsi_cfg,
    render_gsi_cfg,
};
pub use weapons::{
    CS2_ACCURACY_SPEED_FRACTION, Cs2WeaponSpec, classify_cs2_weapon, format_cs2_map_name,
    format_cs2_mode_name,
};
