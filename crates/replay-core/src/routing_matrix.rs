//! Pure-Rust Wave Link-style horizontal audio routing matrix, 5 independent output submixes,
//! custom app grouping, and 1-click audio profiles (`P3-05`).
//!
//! Hardware-agnostic and strictly zero-cost (`0%` CPU, `0` extra WASAPI clients) when
//! [`RoutingMatrixConfig::enabled`] is `false`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::audio_routing::{AudioTrackCategory, normalize_exe_name};
use crate::config::SettingsError;

/// Number of horizontal input channels in the routing matrix.
pub const MIXER_CHANNEL_COUNT: usize = 6;
/// Number of independent output submix buses in the routing matrix.
pub const SUBMIX_BUS_COUNT: usize = 5;

/// Running desktop or audio-session application shown in the Custom App Assignment picker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunningAudioApp {
    /// Normalized lowercase executable filename (e.g. `"soundpad.exe"`, `"discord.exe"`).
    pub exe_name: String,
    /// Friendly display name (e.g. `"Spotify"`, `"Discord"`, `"OBS Studio"`).
    pub display_name: String,
    /// True when the app currently has an active Windows audio render session.
    pub playing_audio: bool,
    /// True when the app has any registered Windows audio session (active or paused).
    pub has_audio_session: bool,
}

/// Input channel rows on the left axis of the horizontal routing matrix.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MixerChannelId {
    /// Active captured game process tree + custom game-grouped executables.
    Game = 0,
    /// Discord, TeamSpeak, Mumble, Steam Voice, etc. + custom voice-grouped executables.
    VoiceChat = 1,
    /// Chrome, Edge, Firefox, Brave, Opera, Vivaldi, Arc + custom browser-grouped executables.
    Browsers = 2,
    /// Spotify, Apple Music, Tidal, VLC, foobar2000, etc. + custom music-grouped executables.
    Music = 3,
    /// Full desktop / uncategorized system audio fallback.
    DesktopOther = 4,
    /// Live microphone (post-RNNoise + post-P3-04 6-stage DSP rack).
    Microphone = 5,
}

impl MixerChannelId {
    pub const ALL: [Self; MIXER_CHANNEL_COUNT] = [
        Self::Game,
        Self::VoiceChat,
        Self::Browsers,
        Self::Music,
        Self::DesktopOther,
        Self::Microphone,
    ];

    /// Channels that can accept custom user-assigned `.exe` process groupings.
    pub const GROUPABLE_APP_CHANNELS: [Self; 4] =
        [Self::Game, Self::VoiceChat, Self::Browsers, Self::Music];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Game => "GAME",
            Self::VoiceChat => "VOICE CHAT",
            Self::Browsers => "BROWSERS",
            Self::Music => "MUSIC",
            Self::DesktopOther => "DESKTOP",
            Self::Microphone => "MICROPHONE",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Game => "GAME",
            Self::VoiceChat => "VOICE",
            Self::Browsers => "BROWSER",
            Self::Music => "MUSIC",
            Self::DesktopOther => "DESK",
            Self::Microphone => "MIC",
        }
    }

    /// Map this mixer channel to its corresponding `P3-01` [`AudioTrackCategory`].
    #[must_use]
    pub const fn to_track_category(self) -> AudioTrackCategory {
        match self {
            Self::Game => AudioTrackCategory::Game,
            Self::VoiceChat => AudioTrackCategory::VoiceChat,
            Self::Browsers => AudioTrackCategory::Browsers,
            Self::Music => AudioTrackCategory::Music,
            Self::DesktopOther => AudioTrackCategory::DesktopAll,
            Self::Microphone => AudioTrackCategory::Microphone,
        }
    }

    /// Map an isolated app [`AudioTrackCategory`] back to its mixer channel row.
    #[must_use]
    pub const fn from_isolated_category(cat: AudioTrackCategory) -> Option<Self> {
        match cat {
            AudioTrackCategory::Game => Some(Self::Game),
            AudioTrackCategory::VoiceChat => Some(Self::VoiceChat),
            AudioTrackCategory::Browsers => Some(Self::Browsers),
            AudioTrackCategory::Music => Some(Self::Music),
            _ => None,
        }
    }
}

/// Five independent output submix buses along the top axis of the routing matrix.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubmixBus {
    /// MasterMix baked into saved MP4 clips (works with zero virtual drivers).
    ClipMix = 0,
    /// Personal headphone/speaker monitoring mix (optional live WASAPI output).
    MonitorMix = 1,
    /// Live broadcast feed for OBS / streaming apps (optional WASAPI output / virtual cable).
    StreamMix = 2,
    /// Clean VOD / DMCA-safe mix (e.g., Stream Mix minus Music) for OBS VOD track.
    VodMix = 3,
    /// Processed voice/mic bus for Discord, meetings, or dual-PC feed.
    VoiceMix = 4,
}

impl SubmixBus {
    pub const ALL: [Self; SUBMIX_BUS_COUNT] = [
        Self::ClipMix,
        Self::MonitorMix,
        Self::StreamMix,
        Self::VodMix,
        Self::VoiceMix,
    ];

    /// Live WASAPI output buses (`MonitorMix`..=`VoiceMix`); `ClipMix` feeds saved MP4 `MasterMix`.
    pub const LIVE_OUTPUT_BUSES: [Self; 4] = [
        Self::MonitorMix,
        Self::StreamMix,
        Self::VodMix,
        Self::VoiceMix,
    ];

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ClipMix => "CLIP MIX",
            Self::MonitorMix => "MONITOR",
            Self::StreamMix => "STREAM",
            Self::VodMix => "VOD CLEAN",
            Self::VoiceMix => "VOICE BUS",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::ClipMix => "Saved MP4 MasterMix (zero-driver)",
            Self::MonitorMix => "Headphone/speaker monitor output",
            Self::StreamMix => "Live broadcast output (OBS / virtual cable)",
            Self::VodMix => "DMCA-safe VOD output (no music)",
            Self::VoiceMix => "Processed DSP mic bus (Discord / dual-PC)",
        }
    }
}

/// One-click Wave Link-style routing profiles (`P3-05`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioProfilePreset {
    /// Balanced gaming clips: all desktop & mic in ClipMix, Music gently tucked to 70%.
    #[default]
    Gaming,
    /// Full streaming setup: StreamMix gets all audio, VodMix strips Music (DMCA-safe),
    /// VoiceMix carries processed Microphone.
    Streaming,
    /// Clean clip & VOD capture: ClipMix & VodMix keep only Game + Microphone (cuts VoiceChat & Music).
    CleanVod,
    /// Voice/meeting focus: prioritizes VoiceChat + Microphone, mutes Game & Music from Clip/Stream.
    Meeting,
    /// User-customized cell routing or gains.
    Custom,
}

impl AudioProfilePreset {
    pub const SELECTABLE: [Self; 4] =
        [Self::Gaming, Self::Streaming, Self::CleanVod, Self::Meeting];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Gaming => "GAMING",
            Self::Streaming => "STREAMING",
            Self::CleanVod => "CLEAN VOD",
            Self::Meeting => "MEETING",
            Self::Custom => "CUSTOM",
        }
    }
}

/// Single routing intersection cell `(channel -> submix bus)`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RouteCell {
    /// Whether this input channel is routed into the target submix bus.
    pub routed: bool,
    /// Per-cell send level in percent (`0..=200`, `100` = unity `0 dB`, `200` = `+6 dB`).
    pub gain_pct: u8,
}

impl Default for RouteCell {
    fn default() -> Self {
        Self {
            routed: false,
            gain_pct: 100,
        }
    }
}

impl RouteCell {
    #[must_use]
    pub const fn on(gain_pct: u8) -> Self {
        Self {
            routed: true,
            gain_pct,
        }
    }

    #[must_use]
    pub const fn off() -> Self {
        Self {
            routed: false,
            gain_pct: 100,
        }
    }

    #[must_use]
    pub fn linear_gain(self) -> f32 {
        if !self.routed || self.gain_pct == 0 {
            0.0
        } else {
            f32::from(self.gain_pct.min(200)) / 100.0
        }
    }
}

/// Output bus configuration (master volume, mute, enable, and optional Windows WASAPI render device).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct SubmixBusConfig {
    /// Enable live output routing for this submix (`ClipMix` is always active when matrix is enabled).
    pub enabled: bool,
    /// Bus master volume in percent (`0..=150`, default `100`).
    pub master_volume_pct: u8,
    /// 1-click bus mute.
    pub muted: bool,
    /// Optional target Windows WASAPI `eRender` device ID (e.g., VB-Cable, Elgato Virtual Audio,
    /// headset, capture card). `None` keeps this bus silent / zero-driver with `0` extra WASAPI clients.
    pub output_device_id: Option<String>,
}

impl Default for SubmixBusConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            master_volume_pct: 100,
            muted: false,
            output_device_id: None,
        }
    }
}

/// Custom user-defined process grouping mapping any `.exe` name onto an isolated mixer channel.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CustomAppRoute {
    /// Executable filename (case-insensitive, e.g. `"soundpad.exe"`, `"obs64.exe"`).
    pub exe_name: String,
    /// Target mixer channel (`Game`, `VoiceChat`, `Browsers`, or `Music`).
    pub channel: MixerChannelId,
}

/// Compact `Copy` real-time routing snapshot pushed inside [`crate::AudioMixParams`] with
/// zero heap allocations on live fader/toggle drags.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RoutingMatrixLive {
    pub enabled: bool,
    pub channel_muted: [bool; MIXER_CHANNEL_COUNT],
    pub channel_gain_pct: [u8; MIXER_CHANNEL_COUNT],
    pub cells: [[RouteCell; SUBMIX_BUS_COUNT]; MIXER_CHANNEL_COUNT],
    pub bus_enabled: [bool; SUBMIX_BUS_COUNT],
    pub bus_muted: [bool; SUBMIX_BUS_COUNT],
    pub bus_master_pct: [u8; SUBMIX_BUS_COUNT],
}

impl Default for RoutingMatrixLive {
    fn default() -> Self {
        RoutingMatrixConfig::default().to_live()
    }
}

impl RoutingMatrixLive {
    /// Effective linear gain (`0.0..=6.0`) for `(channel -> bus)` combining channel mute/gain,
    /// cell routing toggle/gain, and bus enable/mute/master volume.
    #[must_use]
    pub fn effective_gain(&self, ch: MixerChannelId, bus: SubmixBus) -> f32 {
        if !self.enabled {
            return 0.0;
        }
        let ci = ch.index();
        let bi = bus.index();
        if self.channel_muted[ci] || self.bus_muted[bi] {
            return 0.0;
        }
        if bus != SubmixBus::ClipMix && !self.bus_enabled[bi] {
            return 0.0;
        }
        let cell = self.cells[ci][bi];
        if !cell.routed || cell.gain_pct == 0 {
            return 0.0;
        }
        let ch_g = f32::from(self.channel_gain_pct[ci].min(200)) / 100.0;
        let cell_g = cell.linear_gain();
        let bus_g = f32::from(self.bus_master_pct[bi].min(150)) / 100.0;
        ch_g * cell_g * bus_g
    }

    /// True when `ClipMix` should synthesize `MasterMix` from isolated per-app stems (`Game`,
    /// `VoiceChat`, `Browsers`, `Music`) rather than passing `DesktopAll` directly.
    ///
    /// Triggered whenever the routing matrix is enabled and `DesktopOther` is NOT routed to
    /// `ClipMix` (e.g., `CleanVod` or muting Discord/Music out of saved clips).
    #[must_use]
    pub fn clip_mix_uses_isolated_stems(&self) -> bool {
        self.enabled
            && self.effective_gain(MixerChannelId::DesktopOther, SubmixBus::ClipMix) <= 1e-4
    }
}

/// Persistent Wave Link-style 6×5 horizontal audio routing matrix configuration (`P3-05`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct RoutingMatrixConfig {
    /// Master enable toggle (default `false` -> `0%` incremental CPU, `0` extra WASAPI clients).
    pub enabled: bool,
    /// Currently active curated profile (`Gaming`, `Streaming`, `CleanVod`, `Meeting`, `Custom`).
    pub active_profile: AudioProfilePreset,
    /// Per-channel global mute (`[Game, VoiceChat, Browsers, Music, DesktopOther, Microphone]`).
    pub channel_muted: [bool; MIXER_CHANNEL_COUNT],
    /// Per-channel input trim/fader (`0..=200%`, default `100`).
    pub channel_gain_pct: [u8; MIXER_CHANNEL_COUNT],
    /// 6×5 routing grid (`cells[channel][bus]`).
    pub cells: [[RouteCell; SUBMIX_BUS_COUNT]; MIXER_CHANNEL_COUNT],
    /// Per-submix output bus settings (`[ClipMix, MonitorMix, StreamMix, VodMix, VoiceMix]`).
    pub buses: [SubmixBusConfig; SUBMIX_BUS_COUNT],
    /// Custom user-defined app executable groupings stacked onto isolated mixer channels.
    pub custom_app_groups: Vec<CustomAppRoute>,
}

impl Default for RoutingMatrixConfig {
    fn default() -> Self {
        let mut cfg = Self::for_profile(AudioProfilePreset::Gaming);
        cfg.enabled = false;
        cfg
    }
}

impl RoutingMatrixConfig {
    /// Construct a curated routing matrix profile (`enabled = true`, zero-driver by default).
    #[must_use]
    pub fn for_profile(profile: AudioProfilePreset) -> Self {
        let mut buses = std::array::from_fn(|_| SubmixBusConfig::default());
        buses[SubmixBus::ClipMix.index()].enabled = true;

        // Columns: [ClipMix, MonitorMix, StreamMix, VodMix, VoiceMix]
        let cells = match profile {
            AudioProfilePreset::Gaming | AudioProfilePreset::Custom => [
                // Game
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // VoiceChat
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // Browsers
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // Music
                [
                    RouteCell::on(70),
                    RouteCell::on(100),
                    RouteCell::on(60),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // DesktopOther (routed to ClipMix by default in Gaming so uncategorized SFX stay in clips)
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Microphone
                [
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                ],
            ],
            AudioProfilePreset::Streaming => [
                // Game
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // VoiceChat
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(90),
                    RouteCell::on(90),
                    RouteCell::off(),
                ],
                // Browsers
                [
                    RouteCell::on(80),
                    RouteCell::on(100),
                    RouteCell::on(85),
                    RouteCell::on(85),
                    RouteCell::off(),
                ],
                // Music (routed to Stream & Monitor, stripped from VodMix & ClipMix!)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(65),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // DesktopOther (excluded from ClipMix/VodMix so Music doesn't bleed via DesktopAll)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Microphone
                [
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                ],
            ],
            AudioProfilePreset::CleanVod => [
                // Game
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // VoiceChat (cut from ClipMix & VodMix, kept in Monitor & Stream)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Browsers (cut from ClipMix & VodMix)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(80),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Music (cut from ClipMix & VodMix — DMCA safe)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(60),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // DesktopOther (off in ClipMix/VodMix so only clean Game + Mic land in MasterMix)
                [
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Microphone
                [
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                ],
            ],
            AudioProfilePreset::Meeting => [
                // Game (muted in Clip/Stream/VOD)
                [
                    RouteCell::off(),
                    RouteCell::on(40),
                    RouteCell::off(),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // VoiceChat
                [
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::off(),
                ],
                // Browsers
                [
                    RouteCell::on(85),
                    RouteCell::on(100),
                    RouteCell::on(85),
                    RouteCell::on(85),
                    RouteCell::off(),
                ],
                // Music
                [
                    RouteCell::off(),
                    RouteCell::on(40),
                    RouteCell::off(),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // DesktopOther
                [
                    RouteCell::off(),
                    RouteCell::on(80),
                    RouteCell::off(),
                    RouteCell::off(),
                    RouteCell::off(),
                ],
                // Microphone
                [
                    RouteCell::on(100),
                    RouteCell::off(),
                    RouteCell::on(100),
                    RouteCell::on(100),
                    RouteCell::on(100),
                ],
            ],
        };

        Self {
            enabled: true,
            active_profile: if profile == AudioProfilePreset::Custom {
                AudioProfilePreset::Gaming
            } else {
                profile
            },
            channel_muted: [false; MIXER_CHANNEL_COUNT],
            channel_gain_pct: [100; MIXER_CHANNEL_COUNT],
            cells,
            buses,
            custom_app_groups: Vec::new(),
        }
    }

    /// Apply a 1-click [`AudioProfilePreset`] while preserving `enabled`, configured output
    /// device assignments (`output_device_id`), bus enable flags, and custom app groups.
    pub fn apply_profile(&mut self, profile: AudioProfilePreset) {
        if profile == AudioProfilePreset::Custom {
            self.active_profile = AudioProfilePreset::Custom;
            return;
        }
        let tpl = Self::for_profile(profile);
        self.active_profile = profile;
        self.channel_muted = tpl.channel_muted;
        self.channel_gain_pct = tpl.channel_gain_pct;
        self.cells = tpl.cells;
        self.buses[SubmixBus::ClipMix.index()].enabled = true;
    }

    /// Extract the zero-allocation `Copy` live routing snapshot for `AudioMixParams`.
    #[must_use]
    pub fn to_live(&self) -> RoutingMatrixLive {
        let mut bus_enabled = [false; SUBMIX_BUS_COUNT];
        let mut bus_muted = [false; SUBMIX_BUS_COUNT];
        let mut bus_master_pct = [100_u8; SUBMIX_BUS_COUNT];
        for bus in SubmixBus::ALL {
            let bi = bus.index();
            bus_enabled[bi] = if bus == SubmixBus::ClipMix {
                true
            } else {
                self.buses[bi].enabled
            };
            bus_muted[bi] = self.buses[bi].muted;
            bus_master_pct[bi] = self.buses[bi].master_volume_pct.min(150);
        }
        RoutingMatrixLive {
            enabled: self.enabled,
            channel_muted: self.channel_muted,
            channel_gain_pct: self.channel_gain_pct.map(|g| g.min(200)),
            cells: self.cells,
            bus_enabled,
            bus_muted,
            bus_master_pct,
        }
    }

    /// Convert [`Self::custom_app_groups`] into normalized lowercase executable overrides ready
    /// for [`crate::CategoryPolicy::overrides`].
    #[must_use]
    pub fn to_category_policy_overrides(&self) -> BTreeMap<String, AudioTrackCategory> {
        let mut map = BTreeMap::new();
        for entry in &self.custom_app_groups {
            let key = normalize_exe_name(&entry.exe_name);
            if !key.is_empty() {
                let cat = entry.channel.to_track_category();
                if cat.is_isolated_app() {
                    map.insert(key, cat);
                }
            }
        }
        map
    }

    /// Add or update a custom `.exe` -> channel grouping (case-insensitive deduplication).
    pub fn upsert_custom_app(&mut self, exe_name: &str, channel: MixerChannelId) -> bool {
        let normalized = normalize_exe_name(exe_name);
        if normalized.is_empty() || !channel.to_track_category().is_isolated_app() {
            return false;
        }
        if let Some(existing) = self
            .custom_app_groups
            .iter_mut()
            .find(|r| normalize_exe_name(&r.exe_name) == normalized)
        {
            existing.exe_name = normalized;
            existing.channel = channel;
        } else {
            self.custom_app_groups.push(CustomAppRoute {
                exe_name: normalized,
                channel,
            });
        }
        true
    }

    /// Remove a custom `.exe` grouping by normalized filename.
    pub fn remove_custom_app(&mut self, exe_name: &str) {
        let normalized = normalize_exe_name(exe_name);
        self.custom_app_groups
            .retain(|r| normalize_exe_name(&r.exe_name) != normalized);
    }

    /// Extract the 5 optional live WASAPI output device IDs for `MonitorMix..=VoiceMix`.
    #[must_use]
    pub fn output_device_ids(&self) -> [Option<String>; SUBMIX_BUS_COUNT] {
        std::array::from_fn(|i| {
            if i == SubmixBus::ClipMix.index() || !self.buses[i].enabled {
                None
            } else {
                self.buses[i].output_device_id.clone()
            }
        })
    }

    pub fn validate(&self) -> Result<(), SettingsError> {
        for &gain in &self.channel_gain_pct {
            if gain > 200 {
                return Err(SettingsError::OutOfRange {
                    field: "routing_matrix.channel_gain_pct",
                    min: 0,
                    max: 200,
                    actual: u32::from(gain),
                });
            }
        }
        for row in &self.cells {
            for cell in row {
                if cell.gain_pct > 200 {
                    return Err(SettingsError::OutOfRange {
                        field: "routing_matrix.cells.gain_pct",
                        min: 0,
                        max: 200,
                        actual: u32::from(cell.gain_pct),
                    });
                }
            }
        }
        for bus in &self.buses {
            if bus.master_volume_pct > 150 {
                return Err(SettingsError::OutOfRange {
                    field: "routing_matrix.buses.master_volume_pct",
                    min: 0,
                    max: 150,
                    actual: u32::from(bus.master_volume_pct),
                });
            }
        }
        Ok(())
    }
}

/// Transparent `tanh` soft-knee peak limiter above `0.90` linear magnitude, bounded at `ceiling`
/// (e.g. `0.995` for live submix buses, `0.999` for offline export downmix).
#[inline]
#[must_use]
pub fn soft_limit_sample(sample: f32, ceiling: f32) -> f32 {
    const KNEE: f32 = 0.90;
    let abs = sample.abs();
    if abs <= KNEE {
        sample
    } else {
        let headroom = (ceiling - KNEE).max(1e-4);
        let over = (abs - KNEE) / headroom;
        let limited = KNEE + headroom * over.tanh();
        sample.signum() * limited.min(ceiling)
    }
}

/// Sum active stereo `f32` channel blocks into `out` for one [`SubmixBus`], applying all cell,
/// channel, and bus gains plus soft-knee anti-clip limiting.
///
/// Returns the output peak linear magnitude (`0.0..=1.0`). When `suppress_desktop_other == true`
/// (feedback protection when a live output bus targets the exact desktop loopback endpoint),
/// [`MixerChannelId::DesktopOther`] is omitted from the sum.
pub fn mix_submix_bus_block(
    live: &RoutingMatrixLive,
    bus: SubmixBus,
    channels: &[Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT],
    suppress_desktop_other: bool,
    out: &mut [[f32; 2]],
) -> f32 {
    for slot in out.iter_mut() {
        *slot = [0.0, 0.0];
    }
    if !live.enabled {
        return 0.0;
    }

    let mut any_input = false;
    for ch in MixerChannelId::ALL {
        if suppress_desktop_other && ch == MixerChannelId::DesktopOther {
            continue;
        }
        let gain = live.effective_gain(ch, bus);
        if gain <= 1e-5 {
            continue;
        }
        let Some(src) = channels[ch.index()] else {
            continue;
        };
        let n = out.len().min(src.len());
        any_input = true;
        for i in 0..n {
            out[i][0] += src[i][0] * gain;
            out[i][1] += src[i][1] * gain;
        }
    }

    if !any_input {
        return 0.0;
    }

    let mut peak = 0.0_f32;
    for slot in out.iter_mut() {
        let l = soft_limit_sample(slot[0], 0.995);
        let r = soft_limit_sample(slot[1], 0.995);
        slot[0] = l;
        slot[1] = r;
        peak = peak.max(l.abs()).max(r.abs());
    }
    peak
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_matrix_is_disabled_and_zero_gain() {
        let cfg = RoutingMatrixConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.validate(), Ok(()));
        let live = cfg.to_live();
        assert_eq!(
            live.effective_gain(MixerChannelId::Game, SubmixBus::ClipMix),
            0.0
        );
    }

    #[test]
    fn clean_vod_profile_cuts_music_and_voice_chat_from_clip_mix() {
        let mut cfg = RoutingMatrixConfig {
            enabled: true,
            ..RoutingMatrixConfig::default()
        };
        cfg.apply_profile(AudioProfilePreset::CleanVod);
        assert_eq!(cfg.validate(), Ok(()));

        let live = cfg.to_live();
        assert!(live.clip_mix_uses_isolated_stems());
        assert!((live.effective_gain(MixerChannelId::Game, SubmixBus::ClipMix) - 1.0).abs() < 1e-4);
        assert!(
            (live.effective_gain(MixerChannelId::Microphone, SubmixBus::ClipMix) - 1.0).abs()
                < 1e-4
        );
        assert_eq!(
            live.effective_gain(MixerChannelId::VoiceChat, SubmixBus::ClipMix),
            0.0
        );
        assert_eq!(
            live.effective_gain(MixerChannelId::Music, SubmixBus::ClipMix),
            0.0
        );
        assert_eq!(
            live.effective_gain(MixerChannelId::DesktopOther, SubmixBus::ClipMix),
            0.0
        );
    }

    #[test]
    fn custom_app_grouping_normalizes_deduplicates_and_maps_to_policy() {
        let mut cfg = RoutingMatrixConfig::default();
        assert!(cfg.upsert_custom_app("C:\\Tools\\Soundpad.EXE", MixerChannelId::VoiceChat));
        assert!(cfg.upsert_custom_app("soundpad.exe", MixerChannelId::Music));
        assert!(!cfg.upsert_custom_app("mic.exe", MixerChannelId::Microphone));
        assert_eq!(cfg.custom_app_groups.len(), 1);

        let overrides = cfg.to_category_policy_overrides();
        assert_eq!(
            overrides.get("soundpad.exe"),
            Some(&AudioTrackCategory::Music)
        );

        cfg.remove_custom_app("SOUNDPAD.EXE");
        assert!(cfg.custom_app_groups.is_empty());
    }

    #[test]
    fn mix_submix_bus_block_respects_routing_gains_soft_limiter_and_feedback_guard() {
        let mut cfg = RoutingMatrixConfig::for_profile(AudioProfilePreset::Streaming);
        cfg.buses[SubmixBus::StreamMix.index()].enabled = true;
        cfg.buses[SubmixBus::VodMix.index()].enabled = true;
        let live = cfg.to_live();

        let game = vec![[0.5_f32, 0.5]; 480];
        let music = vec![[0.4_f32, 0.4]; 480];
        let desktop = vec![[0.3_f32, 0.3]; 480];
        let channels: [Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT] =
            [Some(&game), None, None, Some(&music), Some(&desktop), None];

        // VodMix excludes Music and DesktopOther -> exact Game level (0.5).
        let mut vod_out = vec![[0.0_f32; 2]; 480];
        let vod_peak =
            mix_submix_bus_block(&live, SubmixBus::VodMix, &channels, false, &mut vod_out);
        assert!((vod_peak - 0.5).abs() < 1e-3, "vod_peak={vod_peak}");

        // StreamMix with `suppress_desktop_other = true` omits DesktopOther -> Game (0.5) + Music (0.4 * 0.65 = 0.26) = 0.76.
        let mut stream_out = vec![[0.0_f32; 2]; 480];
        let stream_peak = mix_submix_bus_block(
            &live,
            SubmixBus::StreamMix,
            &channels,
            true,
            &mut stream_out,
        );
        assert!(
            (stream_peak - 0.76).abs() < 1e-3,
            "expected 0.76, got {stream_peak}"
        );

        // Extreme overload stays strictly bounded below 1.0 via soft-knee limiter.
        let loud = vec![[2.0_f32, -2.0]; 480];
        let hot_channels: [Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT] =
            [Some(&loud), None, None, Some(&loud), None, None];
        let hot_peak = mix_submix_bus_block(
            &live,
            SubmixBus::StreamMix,
            &hot_channels,
            true,
            &mut stream_out,
        );
        assert!(hot_peak < 0.996 && hot_peak > 0.90);
    }
}
