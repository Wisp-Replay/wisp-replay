//! Architectural Obsidian multi-track post-save Audio Studio (`7-Track` & `2-Track` clip editor).
//!
//! Follows standard DAW / NLE direct-manipulation workflows (DaVinci Fairlight, Audacity 4,
//! Premiere Pro, Ableton Live) rendered in Wisp's matte obsidian hairline-grid aesthetic:
//! - Click/drag the time ruler to scrub playhead; `Ctrl+Scroll` or `-`/`+` zooms `1x..8x`.
//! - Click any waveform lane to place playhead; drag horizontally to select a time range on that
//!   track, then press `Del` (Silence), `D` (Duck -12 dB), or `L` (Loop selection) — zero tool-mode
//!   switching.
//! - Drag the left/right edges of any Cut/Duck region to resize it, or right-click to remove it.
//! - Drag the top-left / top-right corner fade handles directly on the waveform canvas for smooth
//!   raised-cosine Fade In / Fade Out (double-click to reset).
//! - Integrated vertical ballistic micro-tick VU meter sits right beside each track's fader.
//! - Single shared Inspector slot (Selected Track FX or Master Mastering) + single compact footer.

use crate::*;
use std::borrow::Cow;

const TRACK_HEADER_W: f32 = 266.0;
const TRACK_METER_STRIP_W: f32 = 10.0;
const TRACK_ROW_H: f32 = 42.0;
const RULER_H: f32 = 22.0;
const MAX_UNDO_HISTORY: usize = 40;
const MIN_ZOOM: f32 = 1.0;
const MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemixQuickPreset {
    CutVoice,
    DmcaSafe,
    GameOnly,
    VoiceFocus,
}

impl RemixQuickPreset {
    fn label(self) -> &'static str {
        match self {
            Self::CutVoice => "Cut voice",
            Self::DmcaSafe => "DMCA safe",
            Self::GameOnly => "Game only",
            Self::VoiceFocus => "Voice focus",
        }
    }
}

/// Active single-slot inspector drawer below the multi-track timeline (never stacked).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemixInspectorTarget {
    Track(usize),
    Master,
}

/// Selected time range `[start_secs, end_secs]` dragged directly on one track's waveform lane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrackTimeSelection {
    pub(crate) track_idx: usize,
    pub(crate) start_secs: f32,
    pub(crate) end_secs: f32,
}

impl TrackTimeSelection {
    fn ordered(self) -> (f32, f32) {
        if self.start_secs <= self.end_secs {
            (self.start_secs, self.end_secs)
        } else {
            (self.end_secs, self.start_secs)
        }
    }

    fn span_secs(self) -> f32 {
        let (s, e) = self.ordered();
        (e - s).max(0.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LaneDragOp {
    /// Dragging a new time-range selection on `track_idx` anchored at `anchor_secs`.
    SelectRange { track_idx: usize },
    /// Resizing the start edge of an existing Cut/Duck region.
    ResizeRegionStart { track_idx: usize, region_idx: usize },
    /// Resizing the end edge of an existing Cut/Duck region.
    ResizeRegionEnd { track_idx: usize, region_idx: usize },
    /// Dragging the top-left corner Fade In handle directly on the waveform canvas.
    FadeIn,
    /// Dragging the top-right corner Fade Out handle directly on the waveform canvas.
    FadeOut,
}

/// Ballistic meter smoother with instant attack, smooth release, and 1.1 s peak hold.
#[derive(Clone, Debug)]
pub(crate) struct TrackMeterBallistics {
    pub(crate) display_db: f32,
    pub(crate) peak_hold_db: f32,
    pub(crate) hold_until: Option<Instant>,
}

impl Default for TrackMeterBallistics {
    fn default() -> Self {
        Self {
            display_db: -120.0,
            peak_hold_db: -120.0,
            hold_until: None,
        }
    }
}

impl TrackMeterBallistics {
    fn update(&mut self, target_db: f32, dt_secs: f32, now: Instant) -> bool {
        let clamped = target_db.clamp(-120.0, 0.0);
        let prev_disp = self.display_db;
        let prev_hold = self.peak_hold_db;

        if clamped >= self.display_db {
            self.display_db = clamped;
        } else {
            self.display_db = (self.display_db - 32.0 * dt_secs).max(clamped).max(-120.0);
        }

        if clamped >= self.peak_hold_db && clamped > -60.0 {
            self.peak_hold_db = clamped;
            self.hold_until = Some(now + Duration::from_millis(1100));
        } else if self.hold_until.is_none_or(|until| now >= until) {
            self.peak_hold_db = (self.peak_hold_db - 22.0 * dt_secs)
                .max(self.display_db)
                .max(-120.0);
        }

        (self.display_db - prev_disp).abs() > 0.05
            || (self.peak_hold_db - prev_hold).abs() > 0.05
            || self.display_db > -60.0
            || self.peak_hold_db > -60.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BookmarkMarkerTone {
    Death,
    Kill,
    Other,
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

fn classify_bookmark_tone(label: &str) -> BookmarkMarkerTone {
    if contains_ascii_ignore_case(label, "DEATH") {
        BookmarkMarkerTone::Death
    } else if contains_ascii_ignore_case(label, "KILL") {
        BookmarkMarkerTone::Kill
    } else {
        BookmarkMarkerTone::Other
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct WaveformMeshScalarKey {
    waveform_rev: u64,
    peaks_ptr: usize,
    peaks_len: usize,
    rms_ptr: usize,
    rms_len: usize,
    data_fp: u64,
    width_bits: u32,
    height_bits: u32,
    duration_bits: u32,
    vis_start_bits: u32,
    vis_end_bits: u32,
    visual_scale_bits: u32,
    delay_ms: i16,
    dimmed: bool,
    accent: Color32,
}

#[derive(Clone, Debug)]
struct CachedTrackWaveformMesh {
    key: WaveformMeshScalarKey,
    regions: Vec<(u32, u32, u32)>,
    origin: egui::Pos2,
    mesh: Arc<egui::Mesh>,
}

fn waveform_data_fingerprint(wf: &TrackWaveformData) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    mix(wf.peaks.len() as u64);
    mix(wf.rms.len() as u64);
    mix(u64::from(wf.is_silent));
    mix(u64::from(wf.peak_db.to_bits()));
    mix(u64::from(wf.rms_db.to_bits()));
    for slice in [wf.peaks.as_slice(), wf.rms.as_slice()] {
        let len = slice.len();
        if len > 0 {
            for idx in [0, len / 4, len / 2, (len * 3) / 4, len - 1] {
                mix(u64::from(slice[idx].to_bits()));
            }
        }
    }
    h
}

fn regions_match_cached(cached: &[(u32, u32, u32)], live: &[RemixMuteRegion]) -> bool {
    cached.len() == live.len()
        && cached.iter().zip(live).all(|(&(s, e, g), r)| {
            s == r.start_secs.to_bits() && e == r.end_secs.to_bits() && g == r.gain.to_bits()
        })
}

/// Complete UI state for the open post-save Multi-Track Audio Studio panel.
pub(crate) struct RemixPanelState {
    pub(crate) path: PathBuf,
    pub(crate) probe: ClipRemixProbe,
    pub(crate) config: RemixMixConfig,
    pub(crate) uncategorized_ack: bool,
    pub(crate) inspector: Option<RemixInspectorTarget>,
    pub(crate) selection: Option<TrackTimeSelection>,
    pub(crate) selection_loop_active: bool,
    lane_drag: Option<(LaneDragOp, f32)>,
    presets_menu_open: bool,
    pub(crate) zoom: f32,
    pub(crate) view_start_frac: f32,
    pub(crate) waveforms: Option<ClipAudioWaveforms>,
    pub(crate) waveforms_rev: u64,
    pub(crate) waveform_loading: bool,
    pub(crate) waveform_rx: Option<Receiver<Result<ClipAudioWaveforms, String>>>,
    waveform_mesh_cache: Vec<Option<CachedTrackWaveformMesh>>,
    pub(crate) waveform_mesh_rebuilds: u64,
    visible_bookmarks_scratch: Vec<(f32, BookmarkMarkerTone)>,
    pub(crate) undo_stack: Vec<RemixMixConfig>,
    pub(crate) redo_stack: Vec<RemixMixConfig>,
    pub(crate) drag_undo_snapshot: Option<RemixMixConfig>,
    pub(crate) track_meters: Vec<TrackMeterBallistics>,
    pub(crate) master_l_meter: TrackMeterBallistics,
    pub(crate) master_r_meter: TrackMeterBallistics,
    pub(crate) last_limiter_gr_db: f32,
    pub(crate) last_duck_atten_db: f32,
    pub(crate) last_meter_tick: Option<Instant>,
}

impl RemixPanelState {
    pub(crate) fn from_probe(
        path: PathBuf,
        probe: ClipRemixProbe,
        cached_waveforms: Option<ClipAudioWaveforms>,
    ) -> Self {
        let tracks: Vec<RemixTrackGain> = probe
            .tracks
            .iter()
            .filter(|t| !t.is_aggregate)
            .map(|t| RemixTrackGain::unity(t.label.clone()))
            .collect();
        let track_count = tracks.len();
        Self {
            path,
            probe,
            config: RemixMixConfig {
                tracks,
                master: RemixMasterSettings::default(),
            },
            uncategorized_ack: false,
            inspector: None,
            selection: None,
            selection_loop_active: false,
            lane_drag: None,
            presets_menu_open: false,
            zoom: 1.0,
            view_start_frac: 0.0,
            waveform_loading: cached_waveforms.is_none(),
            waveforms: cached_waveforms,
            waveforms_rev: 0,
            waveform_rx: None,
            waveform_mesh_cache: vec![None; track_count],
            waveform_mesh_rebuilds: 0,
            visible_bookmarks_scratch: Vec::new(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            drag_undo_snapshot: None,
            track_meters: vec![TrackMeterBallistics::default(); track_count],
            master_l_meter: TrackMeterBallistics::default(),
            master_r_meter: TrackMeterBallistics::default(),
            last_limiter_gr_db: 0.0,
            last_duck_atten_db: 0.0,
            last_meter_tick: None,
        }
    }

    /// True while either a Track FX strip or the Master Mastering strip is expanded.
    pub(crate) fn is_inspector_open(&self) -> bool {
        match self.inspector {
            Some(RemixInspectorTarget::Track(i)) => i < self.config.tracks.len(),
            Some(RemixInspectorTarget::Master) => true,
            None => false,
        }
    }

    /// Layered DAW Escape behavior: dismiss open popup -> clear range selection -> close inspector.
    /// Returns `(handled_internally, clear_selection_loop)`.
    pub(crate) fn dismiss_on_escape(&mut self) -> (bool, bool) {
        if self.presets_menu_open {
            self.presets_menu_open = false;
            return (true, false);
        }
        if self.selection.is_some() {
            self.selection = None;
            let clear_loop = self.selection_loop_active;
            self.selection_loop_active = false;
            return (true, clear_loop);
        }
        if self.inspector.is_some() {
            self.inspector = None;
            return (true, false);
        }
        (false, false)
    }

    /// Poll background waveform scanner; returns newly completed waveforms for caching.
    pub(crate) fn poll_waveform_scan(&mut self) -> Option<ClipAudioWaveforms> {
        let rx = self.waveform_rx.as_ref()?;
        match rx.try_recv() {
            Ok(Ok(wf)) => {
                self.waveform_rx = None;
                self.waveform_loading = false;
                self.waveforms = Some(wf.clone());
                self.waveforms_rev = self.waveforms_rev.wrapping_add(1);
                self.waveform_mesh_cache.fill(None);
                self.recompute_normalize_gain();
                Some(wf)
            }
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                self.waveform_rx = None;
                self.waveform_loading = false;
                None
            }
            Err(mpsc::TryRecvError::Empty) => None,
        }
    }

    pub(crate) fn recompute_normalize_gain(&mut self) {
        if self.config.master.normalize == RemixNormalizeMode::Off {
            self.config.master.normalize_gain = 1.0;
        } else if let Some(ref wf) = self.waveforms {
            self.config.master.normalize_gain = compute_remix_normalize_gain(wf, &self.config);
        }
    }

    pub(crate) fn push_undo(&mut self, prev: RemixMixConfig) {
        if self.undo_stack.last().is_some_and(|last| last == &prev) {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(prev);
        self.redo_stack.clear();
    }

    pub(crate) fn undo(&mut self) -> bool {
        if let Some(prev) = self.undo_stack.pop() {
            let cur = std::mem::replace(&mut self.config, prev);
            self.redo_stack.push(cur);
            self.recompute_normalize_gain();
            true
        } else {
            false
        }
    }

    pub(crate) fn redo(&mut self) -> bool {
        if let Some(next) = self.redo_stack.pop() {
            let cur = std::mem::replace(&mut self.config, next);
            self.undo_stack.push(cur);
            self.recompute_normalize_gain();
            true
        } else {
            false
        }
    }

    /// Zoom timeline smoothly around normalized anchor `anchor_frac` (`0.0..=1.0` in full clip).
    pub(crate) fn set_zoom_around(&mut self, next_zoom: f32, anchor_frac: f32) {
        let old_zoom = self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let new_zoom = next_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (new_zoom - old_zoom).abs() < 1e-4 {
            return;
        }
        let old_span = 1.0 / old_zoom;
        let new_span = 1.0 / new_zoom;
        let rel = ((anchor_frac - self.view_start_frac) / old_span).clamp(0.0, 1.0);
        self.zoom = new_zoom;
        self.view_start_frac = (anchor_frac - rel * new_span).clamp(0.0, (1.0 - new_span).max(0.0));
    }

    fn visible_window_secs(&self, duration_secs: f32) -> (f32, f32) {
        let z = self.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        let span_frac = 1.0 / z;
        let start_frac = self.view_start_frac.clamp(0.0, (1.0 - span_frac).max(0.0));
        (
            start_frac * duration_secs,
            ((start_frac + span_frac).min(1.0)) * duration_secs,
        )
    }

    /// Commit the active time selection as a Cut (`gain = 0.0`) or Duck (`gain = 0.2512`) region.
    pub(crate) fn apply_selection_region(&mut self, gain: f32) -> bool {
        let Some(sel) = self.selection else {
            return false;
        };
        if sel.track_idx >= self.config.tracks.len() || sel.span_secs() < 0.05 {
            return false;
        }
        let (s, e) = sel.ordered();
        let prev = self.config.clone();
        self.push_undo(prev);
        let reg = if gain <= 0.01 {
            RemixMuteRegion::mute(s, e)
        } else {
            RemixMuteRegion::duck(s, e, gain)
        };
        self.config.tracks[sel.track_idx].regions.push(reg);
        self.config.master.bypass_original = false;
        self.selection = None;
        self.recompute_normalize_gain();
        true
    }

    pub(crate) fn update_meters(
        &mut self,
        snap: &LiveMixMeterSnapshot,
        is_playing: bool,
        now: Instant,
    ) -> bool {
        let dt = self
            .last_meter_tick
            .map_or(1.0 / 60.0, |prev| {
                now.saturating_duration_since(prev).as_secs_f32()
            })
            .clamp(0.001, 0.1);
        self.last_meter_tick = Some(now);

        if self.track_meters.len() != self.config.tracks.len() {
            self.track_meters
                .resize(self.config.tracks.len(), TrackMeterBallistics::default());
        }

        let mut animating = false;
        for (idx, track) in self.config.tracks.iter().enumerate() {
            let target = if is_playing && !self.config.master.bypass_original {
                snap.tracks
                    .iter()
                    .find(|m| m.label.eq_ignore_ascii_case(&track.label))
                    .map_or(-120.0, |m| m.peak_db)
            } else {
                -120.0
            };
            animating |= self.track_meters[idx].update(target, dt, now);
        }

        let (ml_target, mr_target) = if is_playing {
            (snap.master_left_db, snap.master_right_db)
        } else {
            (-120.0, -120.0)
        };
        animating |= self.master_l_meter.update(ml_target, dt, now);
        animating |= self.master_r_meter.update(mr_target, dt, now);

        if is_playing {
            self.last_limiter_gr_db = snap.limiter_gr_db;
            self.last_duck_atten_db = snap.duck_atten_db;
        } else {
            self.last_limiter_gr_db = 0.0;
            self.last_duck_atten_db = 0.0;
        }

        animating || self.waveform_loading || snap.loading
    }

    fn active_preset(&self) -> Option<RemixQuickPreset> {
        [
            RemixQuickPreset::CutVoice,
            RemixQuickPreset::DmcaSafe,
            RemixQuickPreset::GameOnly,
            RemixQuickPreset::VoiceFocus,
        ]
        .into_iter()
        .find(|&preset| self.matches_preset(preset))
    }

    fn matches_preset(&self, preset: RemixQuickPreset) -> bool {
        let master = &self.config.master;
        if master.bypass_original
            || master.gain_db_tenths != 0
            || master.fade_in_tenths != 0
            || master.fade_out_tenths != 0
            || master.normalize != RemixNormalizeMode::Off
        {
            return false;
        }
        let tracks_clean = |t: &RemixTrackGain| !t.solo && !t.has_fx() && t.regions.is_empty();
        match preset {
            RemixQuickPreset::CutVoice => {
                !master.auto_duck_enabled
                    && self
                        .config
                        .tracks
                        .iter()
                        .any(|t| t.label.eq_ignore_ascii_case("VoiceChat"))
                    && self.config.tracks.iter().all(|t| {
                        tracks_clean(t)
                            && t.gain_pct == 100
                            && t.muted == t.label.eq_ignore_ascii_case("VoiceChat")
                    })
            }
            RemixQuickPreset::DmcaSafe => {
                !master.auto_duck_enabled
                    && self.config.tracks.iter().any(|t| {
                        t.label.eq_ignore_ascii_case("Music")
                            || t.label.eq_ignore_ascii_case("Browsers")
                    })
                    && self.config.tracks.iter().all(|t| {
                        tracks_clean(t)
                            && t.gain_pct == 100
                            && t.muted
                                == (t.label.eq_ignore_ascii_case("Music")
                                    || t.label.eq_ignore_ascii_case("Browsers"))
                    })
            }
            RemixQuickPreset::GameOnly => {
                !master.auto_duck_enabled
                    && self
                        .config
                        .tracks
                        .iter()
                        .any(|t| t.label.eq_ignore_ascii_case("Game"))
                    && self.config.tracks.iter().all(|t| {
                        tracks_clean(t)
                            && t.gain_pct == 100
                            && t.muted == !t.label.eq_ignore_ascii_case("Game")
                    })
            }
            RemixQuickPreset::VoiceFocus => {
                master.auto_duck_enabled
                    && master.auto_duck_db == 9
                    && self.config.tracks.iter().all(|t| {
                        tracks_clean(t)
                            && !t.muted
                            && if is_voice_label(&t.label) {
                                t.gain_pct == 120
                            } else {
                                t.gain_pct == 55
                            }
                    })
            }
        }
    }

    fn apply_preset(&mut self, preset: RemixQuickPreset) {
        let prev = self.config.clone();
        self.push_undo(prev);
        self.config.master.bypass_original = false;
        match preset {
            RemixQuickPreset::CutVoice => {
                self.config.master.auto_duck_enabled = false;
                for g in &mut self.config.tracks {
                    g.solo = false;
                    g.gain_pct = 100;
                    g.muted = g.label.eq_ignore_ascii_case("VoiceChat");
                }
            }
            RemixQuickPreset::DmcaSafe => {
                self.config.master.auto_duck_enabled = false;
                for g in &mut self.config.tracks {
                    g.solo = false;
                    g.gain_pct = 100;
                    g.muted = g.label.eq_ignore_ascii_case("Music")
                        || g.label.eq_ignore_ascii_case("Browsers");
                }
            }
            RemixQuickPreset::GameOnly => {
                self.config.master.auto_duck_enabled = false;
                for g in &mut self.config.tracks {
                    g.solo = false;
                    g.gain_pct = 100;
                    g.muted = !g.label.eq_ignore_ascii_case("Game");
                }
            }
            RemixQuickPreset::VoiceFocus => {
                self.config.master.auto_duck_enabled = true;
                self.config.master.auto_duck_db = 9;
                for g in &mut self.config.tracks {
                    g.solo = false;
                    g.muted = false;
                    if is_voice_label(&g.label) {
                        g.gain_pct = 120;
                    } else {
                        g.gain_pct = 55;
                    }
                }
            }
        }
        self.recompute_normalize_gain();
    }
}

/// Actions emitted by [`render_audio_remix_editor`] for the parent pinned clip player.
#[derive(Default)]
pub(crate) struct RemixEditorActions {
    pub(crate) config_changed: bool,
    pub(crate) seek_to_secs: Option<f64>,
    /// `Some(Some((s, e)))` starts looping a range selection; `Some(None)` clears selection loop.
    pub(crate) loop_range: Option<Option<(f64, f64)>>,
    pub(crate) start_playing: bool,
    pub(crate) export_mp4: bool,
    pub(crate) export_wav: bool,
    pub(crate) share_discord: bool,
    pub(crate) close_panel: bool,
    pub(crate) request_repaint: bool,
}

fn is_voice_label(label: &str) -> bool {
    matches!(
        AudioTrackCategory::from_handler_name(label),
        Some(AudioTrackCategory::Microphone | AudioTrackCategory::VoiceChat)
    )
}

fn friendly_track_name(label: &str) -> Cow<'static, str> {
    let trimmed = label.trim();
    if trimmed.eq_ignore_ascii_case("game") {
        Cow::Borrowed("Game")
    } else if trimmed.eq_ignore_ascii_case("voicechat") || trimmed.eq_ignore_ascii_case("voice") {
        Cow::Borrowed("Voice chat")
    } else if trimmed.eq_ignore_ascii_case("browsers") || trimmed.eq_ignore_ascii_case("browser") {
        Cow::Borrowed("Browsers")
    } else if trimmed.eq_ignore_ascii_case("music") {
        Cow::Borrowed("Music")
    } else if trimmed.eq_ignore_ascii_case("microphone") || trimmed.eq_ignore_ascii_case("mic") {
        Cow::Borrowed("Microphone")
    } else if trimmed.eq_ignore_ascii_case("systemsound")
        || trimmed.eq_ignore_ascii_case("desktopall")
        || trimmed.eq_ignore_ascii_case("desktop")
    {
        Cow::Borrowed("System sound")
    } else {
        let lower = trimmed.to_ascii_lowercase();
        let mut chars = lower.chars();
        match chars.next() {
            Some(first) => Cow::Owned(format!("{}{}", first.to_uppercase(), chars.as_str())),
            None => Cow::Borrowed("Track"),
        }
    }
}

fn track_visual_identity(label: &str) -> (WispIcon, Color32) {
    match AudioTrackCategory::from_handler_name(label) {
        Some(AudioTrackCategory::Game) => (WispIcon::Crosshair, INDIGO_BORDER),
        Some(AudioTrackCategory::VoiceChat) => (WispIcon::VolumeHigh, CYAN),
        Some(AudioTrackCategory::Browsers) => (WispIcon::Cloud, VIOLET),
        Some(AudioTrackCategory::Music) => (WispIcon::Activity, EMERALD),
        Some(AudioTrackCategory::Microphone) => (WispIcon::Mic, AMBER),
        _ => (WispIcon::Monitor, INDIGO_BORDER),
    }
}

fn format_gain_db_compact(gain_pct: u16, silenced: bool, muted: bool) -> Cow<'static, str> {
    if muted {
        return Cow::Borrowed("Muted");
    }
    if silenced || gain_pct == 0 {
        return Cow::Borrowed("-inf");
    }
    let db = 20.0 * (f32::from(gain_pct) / 100.0).log10();
    if db.abs() < 0.05 {
        Cow::Borrowed("0.0 dB")
    } else {
        Cow::Owned(format!("{db:+.1} dB"))
    }
}

fn format_pan_label(pan: i8) -> String {
    if pan == 0 {
        "Center".to_string()
    } else if pan < 0 {
        format!("L {}", pan.unsigned_abs())
    } else {
        format!("R {pan}")
    }
}

fn db_to_meter_frac(db: f32) -> f32 {
    if db <= -60.0 || !db.is_finite() {
        0.0
    } else {
        ((db + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

fn major_time_step(visible_span_secs: f32, width_px: f32) -> f32 {
    let steps = [0.25_f32, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0];
    let target_ticks = (width_px / 82.0).clamp(3.0, 14.0);
    steps
        .iter()
        .copied()
        .find(|&s| visible_span_secs / s <= target_ticks)
        .unwrap_or(60.0)
}

/// Render the Architectural Obsidian Multi-Track Audio Studio panel inline inside the clip player.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_audio_remix_editor(
    ui: &mut egui::Ui,
    panel: &mut RemixPanelState,
    playhead_secs: f32,
    duration_secs: f32,
    bookmarks: &[ClipBookmark],
    trim_span: Option<(f32, f32)>,
    is_playing: bool,
    export_busy: bool,
    allow_shortcuts: bool,
    live_meters: &LiveMixMeterSnapshot,
) -> RemixEditorActions {
    let mut actions = RemixEditorActions::default();

    if panel.update_meters(live_meters, is_playing, Instant::now()) {
        actions.request_repaint = true;
    }

    let dur = duration_secs.max(0.1);

    // Keep zoomed viewport following the playhead during playback.
    if is_playing && panel.zoom > 1.01 {
        let (vis_s, vis_e) = panel.visible_window_secs(dur);
        if playhead_secs > vis_e || playhead_secs < vis_s {
            let span_frac = 1.0 / panel.zoom;
            panel.view_start_frac =
                ((playhead_secs / dur) - span_frac * 0.12).clamp(0.0, (1.0 - span_frac).max(0.0));
        }
    }

    // Standard DAW keyboard shortcuts when no modal/popup or text input is focused:
    // Ctrl+Z Undo, Ctrl+Y / Ctrl+Shift+Z Redo, B A/B Bypass,
    // Del/Backspace Silence selection, D Duck -12 dB selection, L Loop selection.
    if allow_shortcuts && !panel.presets_menu_open && !ui.ctx().wants_keyboard_input() {
        let mut do_undo = false;
        let mut do_redo = false;
        let mut do_ab = false;
        let mut do_silence_sel = false;
        let mut do_duck_sel = false;
        let mut do_loop_sel = false;
        let has_sel = panel.selection.is_some_and(|s| s.span_secs() >= 0.05);

        ui.input(|i| {
            if i.modifiers.ctrl && i.key_pressed(Key::Z) {
                if i.modifiers.shift {
                    do_redo = true;
                } else {
                    do_undo = true;
                }
            } else if i.modifiers.ctrl && i.key_pressed(Key::Y) {
                do_redo = true;
            } else if !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift {
                if i.key_pressed(Key::B) {
                    do_ab = true;
                } else if has_sel && (i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
                    do_silence_sel = true;
                } else if has_sel && i.key_pressed(Key::D) {
                    do_duck_sel = true;
                } else if has_sel && i.key_pressed(Key::L) {
                    do_loop_sel = true;
                }
            }
        });

        if do_undo && panel.undo() {
            actions.config_changed = true;
        }
        if do_redo && panel.redo() {
            actions.config_changed = true;
        }
        if do_ab {
            panel.config.master.bypass_original = !panel.config.master.bypass_original;
            actions.config_changed = true;
        }
        if do_silence_sel && panel.apply_selection_region(0.0) {
            if panel.selection_loop_active {
                panel.selection_loop_active = false;
                actions.loop_range = Some(None);
            }
            actions.config_changed = true;
        }
        if do_duck_sel && panel.apply_selection_region(0.251_2) {
            if panel.selection_loop_active {
                panel.selection_loop_active = false;
                actions.loop_range = Some(None);
            }
            actions.config_changed = true;
        }
        if do_loop_sel && let Some(sel) = panel.selection {
            let (s, e) = sel.ordered();
            panel.selection_loop_active = true;
            actions.loop_range = Some(Some((f64::from(s), f64::from(e))));
            actions.seek_to_secs = Some(f64::from(s));
            actions.start_playing = true;
        }
    }

    let outer_w = ui.available_width();
    let w = (outer_w - 2.0).max(320.0);
    let has_voice = panel
        .config
        .tracks
        .iter()
        .any(|g| g.label.eq_ignore_ascii_case("VoiceChat"));
    let has_dmca =
        panel.config.tracks.iter().any(|g| {
            g.label.eq_ignore_ascii_case("Music") || g.label.eq_ignore_ascii_case("Browsers")
        });
    let has_game = panel
        .config
        .tracks
        .iter()
        .any(|g| g.label.eq_ignore_ascii_case("Game"));
    let has_any_voice = panel.config.tracks.iter().any(|g| is_voice_label(&g.label));
    let aggregate_labels: Vec<String> = panel
        .probe
        .tracks
        .iter()
        .filter(|t| t.is_aggregate)
        .map(|t| t.label.clone())
        .collect();
    let any_solo = panel.config.tracks.iter().any(|g| !g.muted && g.solo);
    let left_col_w = if w < 680.0 {
        (w * 0.43).clamp(210.0, 246.0)
    } else {
        TRACK_HEADER_W.min(w * 0.36)
    };
    let wave_col_w = (w - left_col_w - 1.0).max(120.0);
    let (vis_start_s, vis_end_s) = panel.visible_window_secs(dur);
    let vis_span_s = (vis_end_s - vis_start_s).max(0.05);
    let mut presets_btn_rect = Rect::NOTHING;

    // Single matte obsidian architectural container (`#09090B`, 0 px corners, 1 px inside outline).
    let card = Frame::NONE
        .fill(BG_OBSIDIAN)
        .inner_margin(Margin::same(1))
        .show(ui, |ui| {
            ui.set_width(w);
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

            // ── BAND 1: CLEAN SINGLE-ROW STUDIO HEADER ────────────────────────────────────
            Frame::NONE
                .fill(BG_OBSIDIAN)
                .inner_margin(Margin::symmetric(10, 5))
                .show(ui, |ui| {
                    ui.set_width((w - 20.0).max(200.0));
                    ui.horizontal(|ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        ui.spacing_mut().item_spacing = vec2(6.0, 0.0);

                        let title_tip = if aggregate_labels.is_empty() {
                            "Mix isolated tracks live during playback. Original clip stays untouched."
                                .to_string()
                        } else {
                            format!(
                                "Mixes isolated stems only ({} excluded so muted tracks never leak). Original clip stays untouched.",
                                aggregate_labels.join(", ")
                            )
                        };
                        icon_widget(
                            ui,
                            WispIcon::Sliders,
                            13.0,
                            IconFill::Solid(INDIGO_BORDER),
                        )
                        .on_hover_text(&title_tip);
                        ui.label(
                            RichText::new("Audio mixer")
                                .font(FontId::proportional(12.0))
                                .strong()
                                .color(TEXT_WHITE),
                        )
                        .on_hover_text(&title_tip);

                        ui.add_space(4.0);

                        // A/B Instant Bypass (`Original` | `Remix`)
                        let mut ab_idx = usize::from(!panel.config.master.bypass_original);
                        if obsidian_segmented_pair(
                            ui,
                            &mut ab_idx,
                            &[
                                ("Original", SegmentTone::Amber),
                                ("Remix", SegmentTone::Emerald),
                            ],
                            22.0,
                        )
                        .on_hover_text("Compare untouched original audio against your live remix (B)")
                        {
                            panel.config.master.bypass_original = ab_idx == 0;
                            actions.config_changed = true;
                        }

                        // Compact Presets dropdown button (replaces 4-5 wide toolbar buttons)
                        let active_preset = panel.active_preset();
                        let preset_lbl = active_preset
                            .map_or("Presets", RemixQuickPreset::label);
                        let p_resp = obsidian_dropdown_btn(
                            ui,
                            preset_lbl,
                            active_preset.is_some() || panel.presets_menu_open,
                            22.0,
                        )
                        .on_hover_text("Apply a quick mix preset or reset all audio edits");
                        presets_btn_rect = p_resp.rect;
                        if p_resp.clicked() {
                            panel.presets_menu_open = !panel.presets_menu_open;
                        }

                        // Contextual Selection Action Strip (ONLY visible when a range is selected!)
                        if let Some(sel) = panel.selection
                            && sel.span_secs() >= 0.05
                        {
                            ui.add_space(4.0);
                            let (s0, s1) = sel.ordered();
                            if obsidian_tone_btn(
                                ui,
                                Some(WispIcon::VolumeOff),
                                "Silence",
                                SegmentTone::Crimson,
                                22.0,
                            )
                            .on_hover_text(format!(
                                "Mute {} from {} to {} (Del)",
                                friendly_track_name(&panel.config.tracks[sel.track_idx].label),
                                format_mm_ss_tenths(s0),
                                format_mm_ss_tenths(s1),
                            ))
                            .clicked()
                                && panel.apply_selection_region(0.0)
                            {
                                if panel.selection_loop_active {
                                    panel.selection_loop_active = false;
                                    actions.loop_range = Some(None);
                                }
                                actions.config_changed = true;
                            }
                            if obsidian_tone_btn(ui, None, "Duck -12 dB", SegmentTone::Amber, 22.0)
                                .on_hover_text("Lower selected range by -12 dB with smooth fade (D)")
                                .clicked()
                                && panel.apply_selection_region(0.251_2)
                            {
                                if panel.selection_loop_active {
                                    panel.selection_loop_active = false;
                                    actions.loop_range = Some(None);
                                }
                                actions.config_changed = true;
                            }
                            if trim_span.is_none() {
                                let loop_active = panel.selection_loop_active;
                                if obsidian_flat_btn(
                                    ui,
                                    Some(WispIcon::Refresh),
                                    "Loop",
                                    loop_active,
                                    22.0,
                                )
                                .on_hover_text("Loop-play only this selected range (L)")
                                .clicked()
                                {
                                    if loop_active {
                                        panel.selection_loop_active = false;
                                        actions.loop_range = Some(None);
                                    } else {
                                        panel.selection_loop_active = true;
                                        actions.loop_range =
                                            Some(Some((f64::from(s0), f64::from(s1))));
                                        actions.seek_to_secs = Some(f64::from(s0));
                                        actions.start_playing = true;
                                    }
                                }
                            }
                            if obsidian_flat_icon_btn(ui, WispIcon::Close, false, 22.0)
                                .on_hover_text("Clear selection")
                                .clicked()
                            {
                                panel.selection = None;
                                if panel.selection_loop_active {
                                    panel.selection_loop_active = false;
                                    actions.loop_range = Some(None);
                                }
                            }
                        }

                        // Right-aligned Undo / Redo / Close
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if obsidian_flat_icon_btn(ui, WispIcon::Close, false, 22.0)
                                .on_hover_text("Close audio mixer (Esc)")
                                .clicked()
                            {
                                actions.close_panel = true;
                            }
                            ui.add_enabled_ui(!panel.redo_stack.is_empty(), |ui| {
                                if obsidian_flat_icon_btn(ui, WispIcon::StepForward, false, 22.0)
                                    .on_hover_text("Redo mixer change (Ctrl+Y)")
                                    .clicked()
                                    && panel.redo()
                                {
                                    actions.config_changed = true;
                                }
                            });
                            ui.add_enabled_ui(!panel.undo_stack.is_empty(), |ui| {
                                if obsidian_flat_icon_btn(ui, WispIcon::StepBack, false, 22.0)
                                    .on_hover_text("Undo mixer change (Ctrl+Z)")
                                    .clicked()
                                    && panel.undo()
                                {
                                    actions.config_changed = true;
                                }
                            });
                        });
                    });
                });

            paint_h_hairline(ui, w);

            // ── BAND 2: TRACKS HEADER + ZOOM + UNIFIED TIME RULER ─────────────────────────
            let (ruler_row_rect, _) = ui.allocate_exact_size(vec2(w, RULER_H), Sense::hover());
            let divider_x = ruler_row_rect.left() + left_col_w;
            let wave_left = divider_x + 1.0;
            let wave_right = ruler_row_rect.right();

            if ui.is_rect_visible(ruler_row_rect) {
                let p = ui.painter();
                p.rect_filled(ruler_row_rect, CornerRadius::ZERO, Color32::from_rgb(11, 11, 15));
                p.line_segment(
                    [
                        pos2(divider_x, ruler_row_rect.top()),
                        pos2(divider_x, ruler_row_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            }

            // Left header inside Band 2: "Tracks" + compact Zoom (- 1x +)
            let left_hdr_rect = Rect::from_min_max(
                pos2(ruler_row_rect.left() + 8.0, ruler_row_rect.top() + 2.0),
                pos2(divider_x - 8.0, ruler_row_rect.bottom() - 2.0),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(left_hdr_rect), |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} tracks", panel.config.tracks.len()))
                            .font(FontId::monospace(9.0))
                            .color(TEXT_LABEL),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        let anchor = (playhead_secs / dur).clamp(0.0, 1.0);
                        ui.add_enabled_ui(panel.zoom < MAX_ZOOM - 0.01, |ui| {
                            if obsidian_mini_toggle(ui, "+", false, SegmentTone::Indigo, false, 18.0, 16.0)
                                .on_hover_text("Zoom timeline in (Ctrl+Scroll)")
                                .clicked()
                            {
                                panel.set_zoom_around((panel.zoom * 1.5).min(MAX_ZOOM), anchor);
                            }
                        });
                        let zoom_lbl = if (panel.zoom - 1.0).abs() < 0.05 {
                            "1x".to_string()
                        } else {
                            format!("{:.1}x", panel.zoom)
                        };
                        if obsidian_mini_toggle(
                            ui,
                            &zoom_lbl,
                            panel.zoom > 1.05,
                            SegmentTone::Indigo,
                            false,
                            28.0,
                            16.0,
                        )
                        .on_hover_text("Timeline zoom level (click to reset to 1x)")
                        .clicked()
                        {
                            panel.zoom = 1.0;
                            panel.view_start_frac = 0.0;
                        }
                        ui.add_enabled_ui(panel.zoom > MIN_ZOOM + 0.01, |ui| {
                            if obsidian_mini_toggle(ui, "-", false, SegmentTone::Indigo, false, 18.0, 16.0)
                                .on_hover_text("Zoom timeline out (Ctrl+Scroll)")
                                .clicked()
                            {
                                panel.set_zoom_around((panel.zoom / 1.5).max(MIN_ZOOM), anchor);
                            }
                        });
                    });
                });
            });

            // Right interactive time ruler (scrub playhead)
            let ruler_rect = Rect::from_min_max(
                pos2(wave_left, ruler_row_rect.top()),
                pos2(wave_right, ruler_row_rect.bottom()),
            );
            let ruler_resp = ui
                .interact(ruler_rect, ui.id().with("remix_ruler"), Sense::click_and_drag())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Click or drag ruler to scrub playhead");
            if !panel.presets_menu_open
                && (ruler_resp.clicked() || ruler_resp.dragged())
                && let Some(pt) = ruler_resp.interact_pointer_pos()
            {
                let frac = ((pt.x - ruler_rect.left()) / ruler_rect.width().max(1.0)).clamp(0.0, 1.0);
                let t = vis_start_s + frac * vis_span_s;
                actions.seek_to_secs = Some(f64::from(t.clamp(0.0, dur)));
            }
            panel.visible_bookmarks_scratch.clear();
            for bm in bookmarks {
                let offset_s = bm.offset_secs as f32;
                if offset_s >= vis_start_s && offset_s <= vis_end_s {
                    panel
                        .visible_bookmarks_scratch
                        .push((offset_s, classify_bookmark_tone(&bm.label)));
                }
            }

            if ui.is_rect_visible(ruler_rect) {
                paint_timeline_ruler(
                    ui.painter(),
                    ruler_rect,
                    vis_start_s,
                    vis_end_s,
                    playhead_secs,
                    trim_span,
                    &panel.visible_bookmarks_scratch,
                );
            }

            paint_h_hairline(ui, w);

            // ── BAND 3: MULTI-TRACK CHANNEL STRIPS + EDGE-TO-EDGE WAVEFORM LANES ──────────
            let track_count = panel.config.tracks.len();
            if panel.waveform_mesh_cache.len() != track_count {
                panel.waveform_mesh_cache.resize(track_count, None);
            }
            let master_eff = panel.config.master.effective_master_gain();
            let bypass_orig = panel.config.master.bypass_original;
            let fade_in_s = panel.config.master.fade_in_secs() as f32;
            let fade_out_s = panel.config.master.fade_out_secs() as f32;
            let major_step = major_time_step(vis_span_s, wave_col_w);

            // Track total waveform canvas vertical bounds for Ctrl+Scroll zoom & fade handles
            let mut lanes_top_y = 0.0_f32;
            let mut lanes_bottom_y = 0.0_f32;

            for idx in 0..track_count {
                if idx > 0 {
                    paint_h_hairline(ui, w);
                }

                let (track_icon, track_accent) =
                    track_visual_identity(&panel.config.tracks[idx].label);
                let display_name = friendly_track_name(&panel.config.tracks[idx].label);
                let probe_track_idx = panel
                    .probe
                    .tracks
                    .iter()
                    .position(|t| t.label.eq_ignore_ascii_case(&panel.config.tracks[idx].label));
                let wf_track_idx = panel.waveforms.as_ref().and_then(|wfs| {
                    wfs.tracks
                        .iter()
                        .position(|t| t.label.eq_ignore_ascii_case(&panel.config.tracks[idx].label))
                });
                let is_selected = panel.inspector == Some(RemixInspectorTarget::Track(idx));

                let (row_rect, _) = ui.allocate_exact_size(vec2(w, TRACK_ROW_H), Sense::hover());
                if idx == 0 {
                    lanes_top_y = row_rect.top();
                }
                lanes_bottom_y = row_rect.bottom();

                let strip_rect = Rect::from_min_max(
                    row_rect.min,
                    pos2(row_rect.left() + left_col_w, row_rect.bottom()),
                );
                let meter_rect = Rect::from_min_max(
                    pos2(strip_rect.right() - TRACK_METER_STRIP_W - 4.0, strip_rect.top() + 4.0),
                    pos2(strip_rect.right() - 4.0, strip_rect.bottom() - 4.0),
                );
                let controls_rect = Rect::from_min_max(
                    pos2(strip_rect.left() + 8.0, strip_rect.top() + 3.0),
                    pos2(meter_rect.left() - 6.0, strip_rect.bottom() - 3.0),
                );
                let lane_rect = Rect::from_min_max(
                    pos2(wave_left, row_rect.top()),
                    pos2(wave_right, row_rect.bottom()),
                );

                // Row background, vertical hairline divider, and integrated vertical peak meter
                let eff_gain = panel.config.tracks[idx].effective_gain(any_solo);
                let silenced = eff_gain <= 0.0;
                if ui.is_rect_visible(row_rect) {
                    let p = ui.painter();
                    let strip_bg = if is_selected {
                        Color32::from_rgb(17, 17, 25)
                    } else {
                        BG_OBSIDIAN
                    };
                    p.rect_filled(strip_rect, CornerRadius::ZERO, strip_bg);
                    p.line_segment(
                        [pos2(divider_x, row_rect.top()), pos2(divider_x, row_rect.bottom())],
                        Stroke::new(1.0_f32, BORDER_GRID),
                    );
                    paint_vertical_track_vu(
                        p,
                        meter_rect,
                        &panel.track_meters[idx],
                        silenced || bypass_orig,
                    );
                }

                // ── Left Channel Strip (Icon + Name, fixed M/S/FX, Fader + dB) ──
                let has_fx = panel.config.tracks[idx].has_fx();
                let region_count = panel.config.tracks[idx].regions.len();

                ui.scope_builder(egui::UiBuilder::new().max_rect(controls_rect), |ui| {
                    ui.spacing_mut().item_spacing = vec2(4.0, 2.0);
                    ui.horizontal(|ui| {
                        let icon_col = if silenced || bypass_orig {
                            TEXT_LABEL
                        } else {
                            track_accent
                        };
                        icon_widget(ui, track_icon, 11.5, IconFill::Solid(icon_col));

                        let name_resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(display_name.as_ref())
                                        .font(FontId::proportional(11.5))
                                        .color(if silenced { TEXT_LABEL } else { TEXT_WHITE }),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                let info_ref = probe_track_idx.map(|i| &panel.probe.tracks[i]);
                                let wf_ref = wf_track_idx.and_then(|i| {
                                    panel.waveforms.as_ref().map(|wfs| &wfs.tracks[i])
                                });
                                ui.label(build_track_tooltip(
                                    display_name.as_ref(),
                                    info_ref,
                                    wf_ref,
                                    &panel.config.tracks[idx],
                                ));
                            });
                        if name_resp.clicked() {
                            panel.inspector = if is_selected {
                                None
                            } else {
                                Some(RemixInspectorTarget::Track(idx))
                            };
                        }

                        // Exception-only provenance indicator
                        if let Some(info) = probe_track_idx.map(|i| &panel.probe.tracks[i]) {
                            match &info.confidence {
                                Some(SourceConfidence::SharedProcessAmbiguous { reason }) => {
                                    icon_widget(
                                        ui,
                                        WispIcon::AlertTriangle,
                                        11.0,
                                        IconFill::Solid(AMBER),
                                    )
                                    .on_hover_text(format!("Shared audio source: {reason}"));
                                }
                                Some(SourceConfidence::Unavailable { reason }) => {
                                    icon_widget(
                                        ui,
                                        WispIcon::AlertTriangle,
                                        11.0,
                                        IconFill::Solid(CRIMSON),
                                    )
                                    .on_hover_text(format!("Track unavailable: {reason}"));
                                }
                                _ => {}
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            let fx_lit = has_fx || region_count > 0;
                            if obsidian_mini_toggle(
                                ui,
                                "FX",
                                is_selected,
                                SegmentTone::Indigo,
                                fx_lit && !is_selected,
                                24.0,
                                16.0,
                            )
                            .on_hover_text(
                                "Open track effects (Pan, Mono, 85 Hz HPF, Noise gate, 3-Band EQ, Sync delay)",
                            )
                            .clicked()
                            {
                                panel.inspector = if is_selected {
                                    None
                                } else {
                                    Some(RemixInspectorTarget::Track(idx))
                                };
                            }

                            let is_solo = panel.config.tracks[idx].solo;
                            if obsidian_mini_toggle(
                                ui,
                                "S",
                                is_solo,
                                SegmentTone::Amber,
                                false,
                                19.0,
                                16.0,
                            )
                            .on_hover_text("Solo this track")
                            .clicked()
                            {
                                let prev = panel.config.clone();
                                panel.push_undo(prev);
                                panel.config.tracks[idx].solo = !is_solo;
                                panel.config.master.bypass_original = false;
                                panel.recompute_normalize_gain();
                                actions.config_changed = true;
                            }

                            let is_muted = panel.config.tracks[idx].muted;
                            if obsidian_mini_toggle(
                                ui,
                                "M",
                                is_muted,
                                SegmentTone::Crimson,
                                false,
                                19.0,
                                16.0,
                            )
                            .on_hover_text("Mute this track")
                            .clicked()
                            {
                                let prev = panel.config.clone();
                                panel.push_undo(prev);
                                panel.config.tracks[idx].muted = !is_muted;
                                panel.config.master.bypass_original = false;
                                panel.recompute_normalize_gain();
                                actions.config_changed = true;
                            }
                        });
                    });

                    // Bottom sub-row: Precision Obsidian Fader + Tabular dB Readout
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let db_col_w = 46.0;
                        let fader_w = (ui.available_width() - db_col_w - 6.0).max(60.0);
                        let mut pct_f = f32::from(panel.config.tracks[idx].gain_pct);
                        let fader_out = paint_obsidian_fader(
                            ui,
                            ui.id().with(("track_gain", idx)),
                            &mut pct_f,
                            0.0..=200.0,
                            100.0,
                            false,
                            if silenced || bypass_orig {
                                TEXT_LABEL
                            } else {
                                track_accent
                            },
                            fader_w,
                            15.0,
                            "Drag to adjust track level (double-click resets to 0.0 dB, Shift for fine step)",
                        );
                        if fader_out.drag_started {
                            panel.drag_undo_snapshot = Some(panel.config.clone());
                        }
                        if fader_out.changed {
                            if fader_out.reset_clicked {
                                let prev = panel.config.clone();
                                panel.push_undo(prev);
                            }
                            panel.config.tracks[idx].gain_pct =
                                pct_f.round().clamp(0.0, 200.0) as u16;
                            panel.config.master.bypass_original = false;
                            panel.recompute_normalize_gain();
                            actions.config_changed = true;
                        }
                        if fader_out.drag_stopped
                            && let Some(prev) = panel.drag_undo_snapshot.take()
                        {
                            panel.push_undo(prev);
                        }

                        let db_txt = format_gain_db_compact(
                            panel.config.tracks[idx].gain_pct,
                            silenced,
                            panel.config.tracks[idx].muted,
                        );
                        let db_col = if panel.config.tracks[idx].muted {
                            CRIMSON
                        } else if silenced {
                            TEXT_LABEL
                        } else if panel.config.tracks[idx].gain_pct > 100 {
                            AMBER
                        } else {
                            TEXT_SECONDARY
                        };
                        ui.allocate_ui_with_layout(
                            vec2(db_col_w, 15.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new(db_txt.as_ref())
                                        .font(FontId::monospace(9.5))
                                        .color(db_col),
                                );
                            },
                        );
                    });
                });

                // ── Right Waveform Lane (Click = Seek, Drag = Range Select, Edge Drag = Resize Region) ──
                let lane_resp = ui.interact(
                    lane_rect,
                    ui.id().with(("track_wave_lane", idx)),
                    Sense::click_and_drag(),
                );
                let x_to_secs = |x: f32| -> f32 {
                    let frac = ((x - lane_rect.left()) / lane_rect.width().max(1.0)).clamp(0.0, 1.0);
                    (vis_start_s + frac * vis_span_s).clamp(0.0, dur)
                };
                let secs_to_x = |t: f32| -> f32 {
                    lane_rect.left() + ((t - vis_start_s) / vis_span_s) * lane_rect.width()
                };

                // Top-row direct-manipulation Fade In & Fade Out corner handle hit detection
                let fi_handle_x = secs_to_x(fade_in_s);
                let fo_handle_x = secs_to_x((dur - fade_out_s).max(0.0));
                let fi_hit = idx == 0
                    && fi_handle_x >= lane_rect.left() - 6.0
                    && fi_handle_x <= lane_rect.right() + 6.0;
                let fo_hit = idx == 0
                    && fo_handle_x >= lane_rect.left() - 6.0
                    && fo_handle_x <= lane_rect.right() + 6.0;
                let hit_fade_in = |pt: egui::Pos2| {
                    fi_hit && (pt.x - fi_handle_x).abs() <= 9.0 && pt.y <= lane_rect.top() + 14.0
                };
                let hit_fade_out = |pt: egui::Pos2| {
                    fo_hit && (pt.x - fo_handle_x).abs() <= 9.0 && pt.y <= lane_rect.top() + 14.0
                };

                // Check if pointer hovers a resizable region edge on this track
                let find_region_edge = |regions: &[RemixMuteRegion], pt: egui::Pos2| -> Option<(usize, bool)> {
                    for (ri, r) in regions.iter().enumerate() {
                        let x0 = secs_to_x(r.start_secs);
                        let x1 = secs_to_x(r.end_secs);
                        if (pt.x - x0).abs() <= 6.0 {
                            return Some((ri, true));
                        }
                        if (pt.x - x1).abs() <= 6.0 {
                            return Some((ri, false));
                        }
                    }
                    None
                };

                let hovered_secs = lane_resp.hover_pos().map(|hp| x_to_secs(hp.x));
                let mut hover_tip: Option<String> = None;
                if let Some(hp) = lane_resp.hover_pos() {
                    if hit_fade_in(hp) {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        hover_tip = Some(format!(
                            "Fade in ({:.1}s)\nDrag inward to adjust, double-click to reset",
                            fade_in_s
                        ));
                    } else if hit_fade_out(hp) {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        hover_tip = Some(format!(
                            "Fade out ({:.1}s)\nDrag inward to adjust, double-click to reset",
                            fade_out_s
                        ));
                    } else if find_region_edge(&panel.config.tracks[idx].regions, hp).is_some() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        hover_tip = Some("Drag edge to resize region".to_string());
                    } else if let Some(ht) = hovered_secs
                        && let Some(reg) = panel.config.tracks[idx]
                            .regions
                            .iter()
                            .find(|r| ht >= r.start_secs && ht <= r.end_secs)
                    {
                        let kind = if reg.is_cut() { "Cut" } else { "Duck -12 dB" };
                        hover_tip = Some(format!(
                            "{kind} ({} to {})\nDrag edges to resize, right-click to remove",
                            format_mm_ss_tenths(reg.start_secs),
                            format_mm_ss_tenths(reg.end_secs),
                        ));
                    } else {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                    }
                }

                // Double-click corner fade handle resets Fade In / Fade Out to 0.0 s
                if !panel.presets_menu_open
                    && lane_resp.double_clicked()
                    && let Some(pt) = lane_resp.interact_pointer_pos()
                {
                    if hit_fade_in(pt) && panel.config.master.fade_in_tenths > 0 {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.master.fade_in_tenths = 0;
                        panel.recompute_normalize_gain();
                        actions.config_changed = true;
                    } else if hit_fade_out(pt) && panel.config.master.fade_out_tenths > 0 {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.master.fade_out_tenths = 0;
                        panel.recompute_normalize_gain();
                        actions.config_changed = true;
                    }
                }

                // Right-click removes any Cut/Duck region under the pointer
                if !panel.presets_menu_open
                    && lane_resp.secondary_clicked()
                    && let Some(pt) = lane_resp.interact_pointer_pos()
                {
                    let t = x_to_secs(pt.x);
                    if let Some(reg_i) = panel.config.tracks[idx]
                        .regions
                        .iter()
                        .position(|r| t >= r.start_secs && t <= r.end_secs)
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.tracks[idx].regions.remove(reg_i);
                        panel.recompute_normalize_gain();
                        actions.config_changed = true;
                    }
                }

                // Single click places playhead (and clears stale selection)
                if !panel.presets_menu_open
                    && lane_resp.clicked()
                    && let Some(pt) = lane_resp.interact_pointer_pos()
                    && !hit_fade_in(pt)
                    && !hit_fade_out(pt)
                {
                    actions.seek_to_secs = Some(f64::from(x_to_secs(pt.x)));
                    panel.selection = None;
                    if panel.selection_loop_active {
                        panel.selection_loop_active = false;
                        actions.loop_range = Some(None);
                    }
                }

                // Drag starts: fade handle > region edge resize > range selection (real DAW priority)
                if !panel.presets_menu_open
                    && lane_resp.drag_started()
                    && let Some(pt) = lane_resp.interact_pointer_pos()
                {
                    if hit_fade_in(pt) {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                        panel.lane_drag = Some((LaneDragOp::FadeIn, x_to_secs(pt.x)));
                    } else if hit_fade_out(pt) {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                        panel.lane_drag = Some((LaneDragOp::FadeOut, x_to_secs(pt.x)));
                    } else if let Some((ri, is_start)) =
                        find_region_edge(&panel.config.tracks[idx].regions, pt)
                    {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                        let op = if is_start {
                            LaneDragOp::ResizeRegionStart {
                                track_idx: idx,
                                region_idx: ri,
                            }
                        } else {
                            LaneDragOp::ResizeRegionEnd {
                                track_idx: idx,
                                region_idx: ri,
                            }
                        };
                        panel.lane_drag = Some((op, x_to_secs(pt.x)));
                    } else {
                        let t = x_to_secs(pt.x);
                        panel.lane_drag = Some((LaneDragOp::SelectRange { track_idx: idx }, t));
                        panel.selection = Some(TrackTimeSelection {
                            track_idx: idx,
                            start_secs: t,
                            end_secs: t,
                        });
                        if panel.selection_loop_active {
                            panel.selection_loop_active = false;
                            actions.loop_range = Some(None);
                        }
                    }
                }

                if lane_resp.dragged()
                    && let Some(pt) = lane_resp.interact_pointer_pos()
                    && let Some((op, _)) = panel.lane_drag
                {
                    let t = x_to_secs(pt.x);
                    match op {
                        LaneDragOp::FadeIn if idx == 0 => {
                            let max_fi = (dur - fade_out_s).clamp(0.0, 5.0);
                            let next_tenths =
                                (t.clamp(0.0, max_fi) * 10.0).round().clamp(0.0, 50.0) as u16;
                            if next_tenths != panel.config.master.fade_in_tenths {
                                panel.config.master.fade_in_tenths = next_tenths;
                                panel.config.master.bypass_original = false;
                                panel.recompute_normalize_gain();
                                actions.config_changed = true;
                            }
                        }
                        LaneDragOp::FadeOut if idx == 0 => {
                            let max_fo = (dur - fade_in_s).clamp(0.0, 5.0);
                            let next_tenths =
                                ((dur - t).clamp(0.0, max_fo) * 10.0).round().clamp(0.0, 50.0)
                                    as u16;
                            if next_tenths != panel.config.master.fade_out_tenths {
                                panel.config.master.fade_out_tenths = next_tenths;
                                panel.config.master.bypass_original = false;
                                panel.recompute_normalize_gain();
                                actions.config_changed = true;
                            }
                        }
                        LaneDragOp::ResizeRegionStart {
                            track_idx,
                            region_idx,
                        } if track_idx == idx => {
                            if let Some(reg) = panel.config.tracks[idx].regions.get_mut(region_idx) {
                                let clamped = t.clamp(0.0, (reg.end_secs - 0.08).max(0.0));
                                if (clamped - reg.start_secs).abs() > 0.005 {
                                    reg.start_secs = clamped;
                                    panel.config.master.bypass_original = false;
                                    panel.recompute_normalize_gain();
                                    actions.config_changed = true;
                                }
                            }
                        }
                        LaneDragOp::ResizeRegionEnd {
                            track_idx,
                            region_idx,
                        } if track_idx == idx => {
                            if let Some(reg) = panel.config.tracks[idx].regions.get_mut(region_idx) {
                                let clamped = t.clamp((reg.start_secs + 0.08).min(dur), dur);
                                if (clamped - reg.end_secs).abs() > 0.005 {
                                    reg.end_secs = clamped;
                                    panel.config.master.bypass_original = false;
                                    panel.recompute_normalize_gain();
                                    actions.config_changed = true;
                                }
                            }
                        }
                        LaneDragOp::SelectRange { track_idx } if track_idx == idx => {
                            if let Some(ref mut sel) = panel.selection {
                                sel.end_secs = t;
                            }
                        }
                        _ => {}
                    }
                }

                if lane_resp.drag_stopped() && panel.lane_drag.is_some() {
                    let ended = panel.lane_drag.take();
                    if let Some((op, _)) = ended {
                        match op {
                            LaneDragOp::SelectRange { .. } => {
                                if panel.selection.is_some_and(|s| s.span_secs() < 0.05) {
                                    panel.selection = None;
                                }
                            }
                            LaneDragOp::FadeIn
                            | LaneDragOp::FadeOut
                            | LaneDragOp::ResizeRegionStart { .. }
                            | LaneDragOp::ResizeRegionEnd { .. } => {
                                if let Some(prev) = panel.drag_undo_snapshot.take()
                                    && prev != panel.config
                                {
                                    panel.push_undo(prev);
                                }
                            }
                        }
                    }
                }

                if let Some(tip) = hover_tip {
                    let _ = lane_resp.on_hover_text(tip);
                }

                if ui.is_rect_visible(lane_rect) {
                    let sel_for_lane = panel.selection.filter(|s| s.track_idx == idx);
                    let waveform_ref =
                        wf_track_idx.and_then(|i| panel.waveforms.as_ref().map(|wfs| &wfs.tracks[i]));
                    paint_track_waveform_lane(
                        ui.painter(),
                        lane_rect,
                        waveform_ref,
                        panel.waveforms_rev,
                        &mut panel.waveform_mesh_cache[idx],
                        &mut panel.waveform_mesh_rebuilds,
                        panel.waveform_loading,
                        &panel.config.tracks[idx],
                        eff_gain * master_eff,
                        silenced || bypass_orig,
                        is_selected,
                        track_accent,
                        dur,
                        vis_start_s,
                        vis_end_s,
                        major_step,
                        playhead_secs,
                        trim_span,
                        &panel.visible_bookmarks_scratch,
                        fade_in_s,
                        fade_out_s,
                        idx == 0,
                        sel_for_lane,
                        hovered_secs,
                    );
                }
            }

            // Ctrl+Scroll zooms waveforms around pointer; Shift+Scroll pans when zoomed.
            let lanes_canvas_rect = Rect::from_min_max(
                pos2(wave_left, lanes_top_y.min(ruler_rect.top())),
                pos2(wave_right, lanes_bottom_y),
            );
            if !panel.presets_menu_open
                && let Some(hp) = ui.input(|i| i.pointer.hover_pos())
                && lanes_canvas_rect.contains(hp)
            {
                let (ctrl, shift, scroll_y, scroll_x) = ui.input(|i| {
                    (
                        i.modifiers.ctrl,
                        i.modifiers.shift,
                        i.smooth_scroll_delta.y,
                        i.smooth_scroll_delta.x,
                    )
                });
                if ctrl && scroll_y.abs() > 0.5 {
                    let frac = ((hp.x - wave_left) / wave_col_w.max(1.0)).clamp(0.0, 1.0);
                    let anchor_frac = ((vis_start_s + frac * vis_span_s) / dur).clamp(0.0, 1.0);
                    let factor = if scroll_y > 0.0 { 1.25 } else { 0.8 };
                    panel.set_zoom_around(panel.zoom * factor, anchor_frac);
                    actions.request_repaint = true;
                } else if panel.zoom > 1.01 && (shift && scroll_y.abs() > 0.5 || scroll_x.abs() > 0.5)
                {
                    let delta = if scroll_x.abs() > 0.5 { -scroll_x } else { -scroll_y };
                    let span_frac = 1.0 / panel.zoom;
                    let step = (delta / wave_col_w.max(1.0)) * span_frac;
                    panel.view_start_frac =
                        (panel.view_start_frac + step).clamp(0.0, (1.0 - span_frac).max(0.0));
                    actions.request_repaint = true;
                }
            }

            // Thin horizontal pan scrollbar (ONLY visible when zoomed > 1x)
            if panel.zoom > 1.01 {
                paint_h_hairline(ui, w);
                let (sb_row, _) = ui.allocate_exact_size(vec2(w, 10.0), Sense::hover());
                let sb_rect = Rect::from_min_max(
                    pos2(wave_left, sb_row.top()),
                    pos2(wave_right, sb_row.bottom()),
                );
                let sb_resp = ui
                    .interact(sb_rect, ui.id().with("remix_hscroll"), Sense::click_and_drag())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let span_frac = 1.0 / panel.zoom;
                if (sb_resp.clicked() || sb_resp.dragged())
                    && let Some(pt) = sb_resp.interact_pointer_pos()
                {
                    let center = ((pt.x - sb_rect.left()) / sb_rect.width().max(1.0)).clamp(0.0, 1.0);
                    panel.view_start_frac =
                        (center - span_frac * 0.5).clamp(0.0, (1.0 - span_frac).max(0.0));
                }
                if ui.is_rect_visible(sb_row) {
                    let p = ui.painter();
                    p.rect_filled(sb_row, CornerRadius::ZERO, BG_OBSIDIAN);
                    p.line_segment(
                        [pos2(divider_x, sb_row.top()), pos2(divider_x, sb_row.bottom())],
                        Stroke::new(1.0_f32, BORDER_GRID),
                    );
                    let x0 = sb_rect.left() + panel.view_start_frac * sb_rect.width();
                    let thumb_w = (span_frac * sb_rect.width()).max(24.0);
                    let thumb = Rect::from_min_size(
                        pos2(x0, sb_rect.top() + 2.0),
                        vec2(thumb_w, sb_rect.height() - 4.0),
                    );
                    p.rect_filled(
                        thumb,
                        CornerRadius::ZERO,
                        if sb_resp.hovered() || sb_resp.dragged() {
                            INDIGO_BORDER
                        } else {
                            Color32::from_rgb(56, 56, 76)
                        },
                    );
                }
            }

            // ── BAND 3b (SINGLE SHARED INSPECTOR SLOT): TRACK FX OR MASTER MASTERING ──────
            match panel.inspector {
                Some(RemixInspectorTarget::Track(sel_idx))
                    if sel_idx < panel.config.tracks.len() =>
                {
                    paint_h_hairline(ui, w);
                    if render_track_fx_drawer(ui, panel, sel_idx, w) {
                        panel.config.master.bypass_original = false;
                        panel.recompute_normalize_gain();
                        actions.config_changed = true;
                    }
                }
                Some(RemixInspectorTarget::Master) => {
                    paint_h_hairline(ui, w);
                    if render_master_inspector_drawer(ui, panel, w) {
                        panel.config.master.bypass_original = false;
                        panel.recompute_normalize_gain();
                        actions.config_changed = true;
                    }
                }
                _ => {}
            }

            // ── UNCATEGORIZED AUDIO DISCLOSURE (ONLY WHEN NEEDED) ────────────────────────
            if panel.probe.uncategorized_in_desktop {
                paint_h_hairline(ui, w);
                let procs = if panel.probe.uncategorized_processes.is_empty() {
                    "uncategorized desktop audio".to_string()
                } else {
                    panel.probe.uncategorized_processes.join(", ")
                };
                Frame::NONE
                    .fill(AMBER_BG)
                    .inner_margin(Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        ui.set_width((w - 20.0).max(200.0));
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(6.0, 3.0);
                            icon_widget(
                                ui,
                                WispIcon::AlertTriangle,
                                12.0,
                                IconFill::Solid(AMBER),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "Other app audio ({procs}) is outside these isolated stems and will be omitted."
                                ))
                                .font(FontId::proportional(11.0))
                                .color(AMBER),
                            );
                            ui.checkbox(
                                &mut panel.uncategorized_ack,
                                RichText::new("Confirm export without these apps")
                                    .font(FontId::proportional(11.0))
                                    .color(TEXT_WHITE),
                            );
                        });
                    });
            }

            paint_h_hairline(ui, w);

            // ── BAND 4: SINGLE COMPACT FOOTER DOCK (MASTER VU + MASTER FX + EXPORTS) ──────
            render_studio_footer_dock(
                ui,
                panel,
                w,
                any_solo,
                trim_span.is_some(),
                export_busy,
                &mut actions,
            );
        });

    // Crisp 4-sided 1 px inside architectural outline so no edge is ever clipped.
    if ui.is_rect_visible(card.response.rect) {
        ui.painter().rect_stroke(
            card.response.rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
    }

    // Floating architectural Presets menu (matte #09090B, 0 px corners, 1 px hairline border)
    if panel.presets_menu_open {
        let menu_pos = pos2(presets_btn_rect.left(), presets_btn_rect.bottom() + 2.0);
        let area_resp = egui::Area::new(ui.id().with("remix_presets_popup"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .show(ui.ctx(), |ui| {
                let frame = Frame::NONE
                    .fill(BG_OBSIDIAN)
                    .stroke(Stroke::new(1.0_f32, BORDER_GRID))
                    .corner_radius(CornerRadius::ZERO)
                    .inner_margin(Margin::same(1))
                    .show(ui, |ui| {
                        ui.set_width(192.0);
                        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);

                        let entries: [(bool, RemixQuickPreset, &str); 4] = [
                            (has_voice, RemixQuickPreset::CutVoice, "Mute voice chat"),
                            (
                                has_dmca,
                                RemixQuickPreset::DmcaSafe,
                                "Mute music and browsers",
                            ),
                            (has_game, RemixQuickPreset::GameOnly, "Keep game audio only"),
                            (
                                has_any_voice && panel.config.tracks.len() >= 2,
                                RemixQuickPreset::VoiceFocus,
                                "Boost voice and duck game",
                            ),
                        ];
                        for (avail, preset, desc) in entries {
                            if !avail {
                                continue;
                            }
                            let active = panel.matches_preset(preset);
                            if obsidian_menu_row(ui, preset.label(), desc, active, false) {
                                panel.apply_preset(preset);
                                panel.presets_menu_open = false;
                                actions.config_changed = true;
                            }
                        }

                        if panel.config.has_custom_edits() {
                            paint_h_hairline(ui, 190.0);
                            if obsidian_menu_row(
                                ui,
                                "Reset all edits",
                                "Restore 0 dB unity mix",
                                false,
                                true,
                            ) {
                                let prev = panel.config.clone();
                                panel.push_undo(prev);
                                for g in &mut panel.config.tracks {
                                    g.reset_all();
                                }
                                panel.config.master = RemixMasterSettings::default();
                                panel.selection = None;
                                if panel.selection_loop_active {
                                    panel.selection_loop_active = false;
                                    actions.loop_range = Some(None);
                                }
                                panel.presets_menu_open = false;
                                actions.config_changed = true;
                            }
                        }
                    });
                frame.response.rect
            });

        let esc_pressed = ui.input(|i| i.key_pressed(Key::Escape));
        let clicked_outside = ui.input(|i| {
            i.pointer.primary_clicked()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !area_resp.inner.contains(p) && !presets_btn_rect.contains(p))
        });
        if esc_pressed || clicked_outside {
            panel.presets_menu_open = false;
        }
    }

    actions
}

fn render_track_fx_drawer(
    ui: &mut egui::Ui,
    panel: &mut RemixPanelState,
    idx: usize,
    width: f32,
) -> bool {
    let mut changed = false;
    let display_name = friendly_track_name(&panel.config.tracks[idx].label);
    let (_, accent) = track_visual_identity(&panel.config.tracks[idx].label);
    let is_voice = is_voice_label(&panel.config.tracks[idx].label);

    Frame::NONE
        .fill(Color32::from_rgb(13, 13, 19))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let inner_w = (width - 20.0).max(200.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(6.0, 5.0);

            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                icon_widget(ui, WispIcon::Sliders, 11.5, IconFill::Solid(accent));
                ui.label(
                    RichText::new(format!("{display_name} effects"))
                        .font(FontId::proportional(11.5))
                        .strong()
                        .color(TEXT_WHITE),
                );
                if is_voice
                    && obsidian_flat_btn(ui, None, "Voice clarity", false, 20.0)
                        .on_hover_text(
                            "Enable 85 Hz HPF, noise gate, +3 dB vocal presence, +2 dB air, and mono center",
                        )
                        .clicked()
                {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    let t = &mut panel.config.tracks[idx];
                    t.mono = true;
                    t.hpf_enabled = true;
                    t.gate_enabled = true;
                    t.eq_low_db = -2;
                    t.eq_mid_db = 3;
                    t.eq_high_db = 2;
                    changed = true;
                }
                if obsidian_flat_btn(ui, None, "De-rumble", false, 20.0)
                    .on_hover_text("Enable 85 Hz high-pass filter and gently tame sub-bass")
                    .clicked()
                {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    let t = &mut panel.config.tracks[idx];
                    t.hpf_enabled = true;
                    t.eq_low_db = -3;
                    changed = true;
                }
                if panel.config.tracks[idx].has_fx()
                    && obsidian_flat_btn(ui, Some(WispIcon::Refresh), "Reset FX", false, 20.0)
                        .on_hover_text("Reset pan, mono, HPF, gate, EQ, and sync delay for this track")
                        .clicked()
                {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    panel.config.tracks[idx].reset_fx();
                    changed = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if obsidian_flat_icon_btn(ui, WispIcon::Close, false, 20.0)
                        .on_hover_text("Hide effects strip")
                        .clicked()
                    {
                        panel.inspector = None;
                    }
                });
            });

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(10.0, 6.0);

                // Pan
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let pan_now = panel.config.tracks[idx].pan;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Pan")
                                .font(FontId::proportional(10.5))
                                .color(TEXT_LABEL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format_pan_label(pan_now))
                                .font(FontId::monospace(9.5))
                                .color(if pan_now == 0 { TEXT_SECONDARY } else { TEXT_WHITE }),
                        );
                    });
                    let mut pan_f = f32::from(pan_now);
                    let out = paint_obsidian_fader(
                        ui,
                        ui.id().with(("fx_pan", idx)),
                        &mut pan_f,
                        -100.0..=100.0,
                        0.0,
                        true,
                        accent,
                        86.0,
                        15.0,
                        "Stereo balance pan (double-click to center)",
                    );
                    if out.drag_started {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                    }
                    if out.changed {
                        if out.reset_clicked {
                            let prev = panel.config.clone();
                            panel.push_undo(prev);
                        }
                        panel.config.tracks[idx].pan = pan_f.round().clamp(-100.0, 100.0) as i8;
                        changed = true;
                    }
                    if out.drag_stopped
                        && let Some(prev) = panel.drag_undo_snapshot.take()
                    {
                        panel.push_undo(prev);
                    }
                });

                // Stereo | Mono
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("Channels")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    let mut ch_idx = usize::from(panel.config.tracks[idx].mono);
                    if obsidian_segmented_pair(
                        ui,
                        &mut ch_idx,
                        &[
                            ("Stereo", SegmentTone::Indigo),
                            ("Mono", SegmentTone::Emerald),
                        ],
                        19.0,
                    )
                    .on_hover_text("Sum left and right channels to centered mono (fixes 1-sided audio)")
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.tracks[idx].mono = ch_idx == 1;
                        changed = true;
                    }
                });

                // HPF 85 Hz
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("High-pass")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    let mut hpf_idx = usize::from(panel.config.tracks[idx].hpf_enabled);
                    if obsidian_segmented_pair(
                        ui,
                        &mut hpf_idx,
                        &[
                            ("Off", SegmentTone::Indigo),
                            ("85 Hz", SegmentTone::Emerald),
                        ],
                        19.0,
                    )
                    .on_hover_text("85 Hz Butterworth high-pass filter removing desk thumps and fan rumble")
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.tracks[idx].hpf_enabled = hpf_idx == 1;
                        changed = true;
                    }
                });

                // Noise Gate
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("Noise gate")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    let mut gate_idx = usize::from(panel.config.tracks[idx].gate_enabled);
                    if obsidian_segmented_pair(
                        ui,
                        &mut gate_idx,
                        &[
                            ("Off", SegmentTone::Indigo),
                            ("-38 dB", SegmentTone::Emerald),
                        ],
                        19.0,
                    )
                    .on_hover_text("Smooth noise gate cutting keyboard clicks and room hum below -38 dBFS")
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.tracks[idx].gate_enabled = gate_idx == 1;
                        changed = true;
                    }
                });

                // 3-Band EQ
                for (band_id, band_name, band_tip, get_val, set_val) in [
                    (
                        "eq_low",
                        "Low",
                        "Low shelf @ 160 Hz (-12 to +12 dB, double-click resets)",
                        (|t: &RemixTrackGain| t.eq_low_db) as fn(&RemixTrackGain) -> i8,
                        (|t: &mut RemixTrackGain, v: i8| t.eq_low_db = v)
                            as fn(&mut RemixTrackGain, i8),
                    ),
                    (
                        "eq_mid",
                        "Mid",
                        "Vocal presence peaking @ 1.8 kHz (-12 to +12 dB, double-click resets)",
                        (|t: &RemixTrackGain| t.eq_mid_db) as fn(&RemixTrackGain) -> i8,
                        (|t: &mut RemixTrackGain, v: i8| t.eq_mid_db = v)
                            as fn(&mut RemixTrackGain, i8),
                    ),
                    (
                        "eq_high",
                        "High",
                        "High shelf @ 7.5 kHz (-12 to +12 dB, double-click resets)",
                        (|t: &RemixTrackGain| t.eq_high_db) as fn(&RemixTrackGain) -> i8,
                        (|t: &mut RemixTrackGain, v: i8| t.eq_high_db = v)
                            as fn(&mut RemixTrackGain, i8),
                    ),
                ] {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let val = get_val(&panel.config.tracks[idx]);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(band_name)
                                    .font(FontId::proportional(10.5))
                                    .color(TEXT_LABEL),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!("{val:+} dB"))
                                    .font(FontId::monospace(9.5))
                                    .color(if val == 0 { TEXT_SECONDARY } else { TEXT_WHITE }),
                            );
                        });
                        let mut vf = f32::from(val);
                        let out = paint_obsidian_fader(
                            ui,
                            ui.id().with((band_id, idx)),
                            &mut vf,
                            -12.0..=12.0,
                            0.0,
                            true,
                            accent,
                            66.0,
                            15.0,
                            band_tip,
                        );
                        if out.drag_started {
                            panel.drag_undo_snapshot = Some(panel.config.clone());
                        }
                        if out.changed {
                            if out.reset_clicked {
                                let prev = panel.config.clone();
                                panel.push_undo(prev);
                            }
                            set_val(
                                &mut panel.config.tracks[idx],
                                vf.round().clamp(-12.0, 12.0) as i8,
                            );
                            changed = true;
                        }
                        if out.drag_stopped
                            && let Some(prev) = panel.drag_undo_snapshot.take()
                        {
                            panel.push_undo(prev);
                        }
                    });
                }

                // Sync offset (-250..+250 ms)
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let delay_now = panel.config.tracks[idx].delay_ms;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Sync offset")
                                .font(FontId::proportional(10.5))
                                .color(TEXT_LABEL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("{delay_now:+} ms"))
                                .font(FontId::monospace(9.5))
                                .color(if delay_now == 0 {
                                    TEXT_SECONDARY
                                } else {
                                    AMBER
                                }),
                        );
                    });
                    let mut df = f32::from(delay_now);
                    let out = paint_obsidian_fader(
                        ui,
                        ui.id().with(("fx_delay", idx)),
                        &mut df,
                        -250.0..=250.0,
                        0.0,
                        true,
                        AMBER,
                        82.0,
                        15.0,
                        "Shift track earlier (-) or later (+) to fix sync drift (double-click resets to 0 ms)",
                    );
                    if out.drag_started {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                    }
                    if out.changed {
                        if out.reset_clicked {
                            let prev = panel.config.clone();
                            panel.push_undo(prev);
                        }
                        panel.config.tracks[idx].delay_ms =
                            df.round().clamp(-250.0, 250.0) as i16;
                        changed = true;
                    }
                    if out.drag_stopped
                        && let Some(prev) = panel.drag_undo_snapshot.take()
                    {
                        panel.push_undo(prev);
                    }
                });
            });

            if !panel.config.tracks[idx].regions.is_empty() {
                let mut remove_idx: Option<usize> = None;
                let mut clear_all = false;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                    ui.label(
                        RichText::new("Regions")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    for (ri, reg) in panel.config.tracks[idx].regions.iter().enumerate() {
                        let kind = if reg.is_cut() { "Cut" } else { "Duck" };
                        let tone = if reg.is_cut() {
                            SegmentTone::Crimson
                        } else {
                            SegmentTone::Amber
                        };
                        let lbl = format!(
                            "{kind} {} - {}",
                            format_mm_ss_tenths(reg.start_secs),
                            format_mm_ss_tenths(reg.end_secs)
                        );
                        if obsidian_mini_toggle(ui, &lbl, true, tone, false, 0.0, 18.0)
                            .on_hover_text("Click to remove this region")
                            .clicked()
                        {
                            remove_idx = Some(ri);
                        }
                    }
                    if panel.config.tracks[idx].regions.len() > 1
                        && obsidian_flat_btn(ui, None, "Clear regions", false, 18.0).clicked()
                    {
                        clear_all = true;
                    }
                });
                if let Some(ri) = remove_idx {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    panel.config.tracks[idx].regions.remove(ri);
                    changed = true;
                } else if clear_all {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    panel.config.tracks[idx].regions.clear();
                    changed = true;
                }
            }
        });

    changed
}

fn render_master_inspector_drawer(
    ui: &mut egui::Ui,
    panel: &mut RemixPanelState,
    width: f32,
) -> bool {
    let mut changed = false;

    Frame::NONE
        .fill(Color32::from_rgb(13, 13, 19))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let inner_w = (width - 20.0).max(200.0);
            ui.set_width(inner_w);
            ui.spacing_mut().item_spacing = vec2(6.0, 5.0);

            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::Sliders,
                    11.5,
                    IconFill::Solid(INDIGO_BORDER),
                );
                ui.label(
                    RichText::new("Master bus")
                        .font(FontId::proportional(11.5))
                        .strong()
                        .color(TEXT_WHITE),
                );
                if panel.config.master.has_edits()
                    && obsidian_flat_btn(ui, Some(WispIcon::Refresh), "Reset master", false, 20.0)
                        .on_hover_text("Reset master trim, fades, auto-duck, and normalization")
                        .clicked()
                {
                    let prev = panel.config.clone();
                    panel.push_undo(prev);
                    panel.config.master = RemixMasterSettings::default();
                    changed = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if obsidian_flat_icon_btn(ui, WispIcon::Close, false, 20.0)
                        .on_hover_text("Hide master strip")
                        .clicked()
                    {
                        panel.inspector = None;
                    }
                });
            });

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(12.0, 6.0);

                // Master Output Trim (-12..+6 dB)
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let m_db = panel.config.master.gain_db();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Output trim")
                                .font(FontId::proportional(10.5))
                                .color(TEXT_LABEL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(if m_db.abs() < 0.05 {
                                "0.0 dB".to_string()
                            } else {
                                format!("{m_db:+.1} dB")
                            })
                            .font(FontId::monospace(9.5))
                            .color(if m_db.abs() < 0.05 {
                                TEXT_SECONDARY
                            } else {
                                TEXT_WHITE
                            }),
                        );
                    });
                    let mut db_f = m_db;
                    let out = paint_obsidian_fader(
                        ui,
                        ui.id().with("master_gain_fader"),
                        &mut db_f,
                        -12.0..=6.0,
                        0.0,
                        true,
                        INDIGO_BORDER,
                        92.0,
                        15.0,
                        "Master bus trim (-12.0 to +6.0 dB, double-click resets to 0.0 dB)",
                    );
                    if out.drag_started {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                    }
                    if out.changed {
                        if out.reset_clicked {
                            let prev = panel.config.clone();
                            panel.push_undo(prev);
                        }
                        panel.config.master.gain_db_tenths =
                            (db_f * 10.0).round().clamp(-120.0, 60.0) as i16;
                        changed = true;
                    }
                    if out.drag_stopped
                        && let Some(prev) = panel.drag_undo_snapshot.take()
                    {
                        panel.push_undo(prev);
                    }
                });

                // Sidechain Auto-Duck
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new("Auto-duck")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    let mut duck_idx = if !panel.config.master.auto_duck_enabled {
                        0
                    } else if panel.config.master.auto_duck_db <= 7 {
                        1
                    } else {
                        2
                    };
                    if obsidian_segmented_pair(
                        ui,
                        &mut duck_idx,
                        &[
                            ("Off", SegmentTone::Indigo),
                            ("-6 dB", SegmentTone::Emerald),
                            ("-12 dB", SegmentTone::Emerald),
                        ],
                        19.0,
                    )
                    .on_hover_text(
                        "Automatically lowers game, music, and browser audio while microphone or voice chat speaks",
                    )
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        match duck_idx {
                            0 => panel.config.master.auto_duck_enabled = false,
                            1 => {
                                panel.config.master.auto_duck_enabled = true;
                                panel.config.master.auto_duck_db = 6;
                            }
                            _ => {
                                panel.config.master.auto_duck_enabled = true;
                                panel.config.master.auto_duck_db = 12;
                            }
                        }
                        changed = true;
                    }
                });

                // Loudness / Peak Normalize
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let norm_label = if panel.config.master.normalize == RemixNormalizeMode::Off {
                        "Normalize".to_string()
                    } else {
                        let ndb = 20.0 * panel.config.master.normalize_gain.max(1e-4).log10();
                        format!("Normalize ({ndb:+.1} dB)")
                    };
                    ui.label(
                        RichText::new(norm_label)
                            .font(FontId::proportional(10.5))
                            .color(TEXT_LABEL),
                    );
                    let mut norm_idx = match panel.config.master.normalize {
                        RemixNormalizeMode::Off => 0,
                        RemixNormalizeMode::PeakMinus1Db => 1,
                        RemixNormalizeMode::LoudnessMinus14 => 2,
                    };
                    if obsidian_segmented_pair(
                        ui,
                        &mut norm_idx,
                        &[
                            ("Off", SegmentTone::Indigo),
                            ("-1 dB", SegmentTone::Emerald),
                            ("-14 LUFS", SegmentTone::Emerald),
                        ],
                        19.0,
                    )
                    .on_hover_text(
                        "Auto-levels master output loudness from scanned track peaks (Peak -1 dBFS or -14 LUFS broadcast target)",
                    )
                    {
                        let prev = panel.config.clone();
                        panel.push_undo(prev);
                        panel.config.master.normalize = match norm_idx {
                            1 => RemixNormalizeMode::PeakMinus1Db,
                            2 => RemixNormalizeMode::LoudnessMinus14,
                            _ => RemixNormalizeMode::Off,
                        };
                        changed = true;
                    }
                });

                // Exact Fade In / Fade Out fine faders (synced 1:1 with the timeline corner handles)
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let fi = f32::from(panel.config.master.fade_in_tenths) / 10.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Fade in")
                                .font(FontId::proportional(10.5))
                                .color(TEXT_LABEL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("{fi:.1}s"))
                                .font(FontId::monospace(9.5))
                                .color(if fi > 0.0 { TEXT_WHITE } else { TEXT_SECONDARY }),
                        );
                    });
                    let mut fi_f = fi;
                    let out = paint_obsidian_fader(
                        ui,
                        ui.id().with("master_fade_in"),
                        &mut fi_f,
                        0.0..=5.0,
                        0.0,
                        false,
                        INDIGO_BORDER,
                        72.0,
                        15.0,
                        "Master fade-in duration (also draggable from top-left waveform corner)",
                    );
                    if out.drag_started {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                    }
                    if out.changed {
                        if out.reset_clicked {
                            let prev = panel.config.clone();
                            panel.push_undo(prev);
                        }
                        panel.config.master.fade_in_tenths =
                            (fi_f * 10.0).round().clamp(0.0, 50.0) as u16;
                        changed = true;
                    }
                    if out.drag_stopped
                        && let Some(prev) = panel.drag_undo_snapshot.take()
                    {
                        panel.push_undo(prev);
                    }
                });

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    let fo = f32::from(panel.config.master.fade_out_tenths) / 10.0;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Fade out")
                                .font(FontId::proportional(10.5))
                                .color(TEXT_LABEL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("{fo:.1}s"))
                                .font(FontId::monospace(9.5))
                                .color(if fo > 0.0 { TEXT_WHITE } else { TEXT_SECONDARY }),
                        );
                    });
                    let mut fo_f = fo;
                    let out = paint_obsidian_fader(
                        ui,
                        ui.id().with("master_fade_out"),
                        &mut fo_f,
                        0.0..=5.0,
                        0.0,
                        false,
                        INDIGO_BORDER,
                        72.0,
                        15.0,
                        "Master fade-out duration (also draggable from top-right waveform corner)",
                    );
                    if out.drag_started {
                        panel.drag_undo_snapshot = Some(panel.config.clone());
                    }
                    if out.changed {
                        if out.reset_clicked {
                            let prev = panel.config.clone();
                            panel.push_undo(prev);
                        }
                        panel.config.master.fade_out_tenths =
                            (fo_f * 10.0).round().clamp(0.0, 50.0) as u16;
                        changed = true;
                    }
                    if out.drag_stopped
                        && let Some(prev) = panel.drag_undo_snapshot.take()
                    {
                        panel.push_undo(prev);
                    }
                });
            });
        });

    changed
}

fn render_studio_footer_dock(
    ui: &mut egui::Ui,
    panel: &mut RemixPanelState,
    width: f32,
    any_solo: bool,
    is_trimming: bool,
    export_busy: bool,
    actions: &mut RemixEditorActions,
) {
    Frame::NONE
        .fill(BG_OBSIDIAN)
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let inner_w = (width - 20.0).max(200.0);
            ui.set_width(inner_w);
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);

                // Stereo Master L / R Live Micro-Tick VU Meter
                let vu_block_w = (inner_w * 0.28).clamp(138.0, 210.0);
                let (vu_rect, vu_resp) =
                    ui.allocate_exact_size(vec2(vu_block_w, 24.0), Sense::hover());
                if ui.is_rect_visible(vu_rect) {
                    paint_master_stereo_vu(
                        ui.painter(),
                        vu_rect,
                        &panel.master_l_meter,
                        &panel.master_r_meter,
                        panel.config.master.bypass_original,
                    );
                }
                vu_resp.on_hover_text(format!(
                    "Master bus output\nLeft: {}\nRight: {}",
                    format_meter_db(panel.master_l_meter.display_db),
                    format_meter_db(panel.master_r_meter.display_db),
                ));

                // Compact Master Bus Inspector toggle (keeps mastering knobs out of the way until needed)
                let master_open = panel.inspector == Some(RemixInspectorTarget::Master);
                let master_active = panel.config.master.has_edits();
                let master_btn = obsidian_flat_btn_lit(
                    ui,
                    Some(WispIcon::Sliders),
                    "Master",
                    master_open,
                    master_active && !master_open,
                    24.0,
                )
                .on_hover_text(
                    "Open master bus controls (Output trim, Auto-duck, Loudness normalize, Fade in/out)",
                );
                if master_btn.clicked() {
                    panel.inspector = if master_open {
                        None
                    } else {
                        Some(RemixInspectorTarget::Master)
                    };
                }

                // Live conditional telemetry indicators (only shown when actively engaging!)
                if panel.last_limiter_gr_db < -0.3 {
                    ui.label(
                        RichText::new(format!("Lim {:.1} dB", panel.last_limiter_gr_db))
                            .font(FontId::monospace(9.5))
                            .color(AMBER),
                    )
                    .on_hover_text("Soft-knee limiter preventing output clipping");
                }
                if panel.last_duck_atten_db < -0.3 {
                    ui.label(
                        RichText::new(format!("Duck {:.1} dB", panel.last_duck_atten_db))
                            .font(FontId::monospace(9.5))
                            .color(CYAN),
                    )
                    .on_hover_text("Auto-ducker lowering game/music while voice speaks");
                }

                // Right-aligned exports (1 filled primary CTA: Export remix)
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let can_export = !export_busy
                        && (!panel.probe.uncategorized_in_desktop || panel.uncategorized_ack);
                    let any_audible = panel
                        .config
                        .tracks
                        .iter()
                        .any(|g| g.effective_gain(any_solo) > 0.0);
                    let exp_lbl = if !any_audible {
                        "Export silent copy"
                    } else if is_trimming {
                        "Export trimmed remix"
                    } else {
                        "Export remix"
                    };

                    ui.add_enabled_ui(can_export, |ui| {
                        if obsidian_primary_btn(ui, WispIcon::Save, exp_lbl, 24.0)
                            .on_hover_text(if is_trimming {
                                "Export trimmed clip with this audio mix and lossless video copy (original stays untouched)"
                            } else {
                                "Write <clip>_remix.mp4 with bit-for-bit lossless video copy (original stays untouched)"
                            })
                            .clicked()
                        {
                            actions.export_mp4 = true;
                        }

                        if obsidian_flat_btn(ui, Some(WispIcon::Zap), "Share mix", false, 24.0)
                            .on_hover_text(
                                "Open Discord Share using this live audio mix (<10 / 25 / 50 / 100 MB + clipboard)",
                            )
                            .clicked()
                        {
                            actions.share_discord = true;
                        }

                        if obsidian_flat_btn(ui, Some(WispIcon::Archive), "WAV", false, 24.0)
                            .on_hover_text("Export standalone 48 kHz stereo PCM .wav mixdown")
                            .clicked()
                        {
                            actions.export_wav = true;
                        }
                    });
                });
            });
        });
}

fn format_meter_db(db: f32) -> String {
    if db <= -60.0 {
        "-inf dB".to_string()
    } else {
        format!("{db:+.1} dB")
    }
}

fn build_track_tooltip(
    display_name: &str,
    info: Option<&ClipAudioTrackInfo>,
    wf: Option<&TrackWaveformData>,
    gain: &RemixTrackGain,
) -> String {
    let mut lines = vec![format!("{display_name} ({}%)", gain.gain_pct)];
    if let Some(i) = info {
        lines.push(format!("{} Hz, {} ch", i.sample_rate, i.channels));
        if let Some(ref conf) = i.confidence {
            match conf {
                SourceConfidence::IsolatedVerified => {
                    lines.push("Source: isolated process tree verified".to_string());
                }
                SourceConfidence::MultiProcessGrouped { root_pids } => {
                    lines.push(format!("Source: grouped {} process trees", root_pids.len()));
                }
                SourceConfidence::SharedProcessAmbiguous { reason } => {
                    lines.push(format!("Shared source: {reason}"));
                }
                SourceConfidence::Unavailable { reason } => {
                    lines.push(format!("Unavailable: {reason}"));
                }
            }
        }
    }
    if let Some(w) = wf {
        if w.is_silent {
            lines.push("Signal: silent throughout clip".to_string());
        } else {
            lines.push(format!(
                "Peak {:.1} dBFS, RMS {:.1} dBFS",
                w.peak_db, w.rms_db
            ));
        }
    }
    lines.push("Click to open track effects".to_string());
    lines.join("\n")
}

// ── Architectural Obsidian Painting Helpers (0 px corners, 1 px hairlines, zero slop) ───────

fn paint_h_hairline(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 1.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().line_segment(
            [rect.left_center(), rect.right_center()],
            Stroke::new(1.0_f32, BORDER_GRID),
        );
    }
}

fn obsidian_flat_btn(
    ui: &mut egui::Ui,
    icon: Option<WispIcon>,
    label: &str,
    active: bool,
    height: f32,
) -> egui::Response {
    obsidian_flat_btn_lit(ui, icon, label, active, false, height)
}

fn obsidian_flat_btn_lit(
    ui: &mut egui::Ui,
    icon: Option<WispIcon>,
    label: &str,
    active: bool,
    emerald_lit: bool,
    height: f32,
) -> egui::Response {
    let theme = active_theme(ui.ctx());
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_WHITE);
    let icon_sz = 11.5_f32;
    let gap = if icon.is_some() && !label.is_empty() {
        5.0
    } else {
        0.0
    };
    let pad_x = 8.0;
    let content_w = if icon.is_some() { icon_sz } else { 0.0 } + gap + galley.size().x;
    let w = (content_w + pad_x * 2.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let (fill, border, fg) = if !enabled {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_LABEL)
        } else if active {
            (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
        } else if emerald_lit {
            (Color32::from_rgb(13, 30, 22), EMERALD_BORDER, EMERALD)
        } else if hovered {
            (
                Color32::from_rgb(18, 18, 26),
                theme.border_active,
                TEXT_WHITE,
            )
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_SECONDARY)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        if let Some(ic) = icon {
            let ic_col = if !enabled {
                TEXT_LABEL
            } else if active {
                INDIGO_BORDER
            } else if emerald_lit {
                EMERALD
            } else if hovered {
                TEXT_WHITE
            } else {
                TEXT_SECONDARY
            };
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(start_x + icon_sz * 0.5, cy),
                icon_sz,
                ic,
                IconFill::Solid(ic_col),
            );
        }
        if !label.is_empty() {
            let tx = start_x + if icon.is_some() { icon_sz + gap } else { 0.0 };
            p.text(pos2(tx, cy), egui::Align2::LEFT_CENTER, label, font, fg);
        }
    }
    resp
}

fn obsidian_dropdown_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    height: f32,
) -> egui::Response {
    let theme = active_theme(ui.ctx());
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_WHITE);
    let chevron_sz = 10.5_f32;
    let gap = 5.0;
    let pad_x = 8.0;
    let content_w = galley.size().x + gap + chevron_sz;
    let w = (content_w + pad_x * 2.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        let (fill, border, fg) = if active {
            (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
        } else if hovered {
            (
                Color32::from_rgb(18, 18, 26),
                theme.border_active,
                TEXT_WHITE,
            )
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_SECONDARY)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        p.text(
            pos2(start_x, cy),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
        paint_icon_centered(
            p,
            ui.ctx(),
            pos2(start_x + galley.size().x + gap + chevron_sz * 0.5, cy),
            chevron_sz,
            WispIcon::ChevronDown,
            IconFill::Solid(if active { INDIGO_BORDER } else { fg }),
        );
    }
    resp
}

fn obsidian_menu_row(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    active: bool,
    danger: bool,
) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 34.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        let bg = if active {
            INDIGO_TINT
        } else if hovered {
            if danger {
                CRIMSON_BG
            } else {
                Color32::from_rgb(20, 20, 30)
            }
        } else {
            BG_OBSIDIAN
        };
        p.rect_filled(rect, CornerRadius::ZERO, bg);
        let title_col = if danger {
            CRIMSON
        } else if active || hovered {
            TEXT_WHITE
        } else {
            TEXT_SECONDARY
        };
        p.text(
            pos2(rect.left() + 10.0, rect.top() + 11.0),
            egui::Align2::LEFT_CENTER,
            title,
            FontId::proportional(11.0),
            title_col,
        );
        p.text(
            pos2(rect.left() + 10.0, rect.bottom() - 9.0),
            egui::Align2::LEFT_CENTER,
            desc,
            FontId::proportional(9.5),
            TEXT_LABEL,
        );
        if active {
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(rect.right() - 12.0, rect.center().y),
                11.0,
                WispIcon::Check,
                IconFill::Solid(INDIGO_BORDER),
            );
        }
    }
    resp.clicked()
}

fn obsidian_tone_btn(
    ui: &mut egui::Ui,
    icon: Option<WispIcon>,
    label: &str,
    tone: SegmentTone,
    height: f32,
) -> egui::Response {
    let (fill, border, fg) = tone.colors();
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), fg);
    let icon_sz = 11.0_f32;
    let gap = if icon.is_some() { 5.0 } else { 0.0 };
    let pad_x = 8.0;
    let content_w = if icon.is_some() { icon_sz } else { 0.0 } + gap + galley.size().x;
    let w = (content_w + pad_x * 2.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hover_fill = if resp.hovered() {
            Color32::from_rgb(
                fill.r().saturating_add(16),
                fill.g().saturating_add(16),
                fill.b().saturating_add(18),
            )
        } else {
            fill
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            hover_fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        if let Some(ic) = icon {
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(start_x + icon_sz * 0.5, cy),
                icon_sz,
                ic,
                IconFill::Solid(fg),
            );
        }
        p.text(
            pos2(
                start_x + if icon.is_some() { icon_sz + gap } else { 0.0 },
                cy,
            ),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    }
    resp
}

fn obsidian_flat_icon_btn(
    ui: &mut egui::Ui,
    icon: WispIcon,
    active: bool,
    size: f32,
) -> egui::Response {
    let theme = active_theme(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(size, size), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let (fill, border, ic_col) = if !enabled {
            (BG_OBSIDIAN, BORDER_GRID, Color32::from_rgb(66, 66, 82))
        } else if active {
            (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE)
        } else if hovered {
            (
                Color32::from_rgb(18, 18, 26),
                theme.border_active,
                TEXT_WHITE,
            )
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_SECONDARY)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        paint_icon_centered(
            p,
            ui.ctx(),
            rect.center(),
            12.0,
            icon,
            IconFill::Solid(ic_col),
        );
    }
    resp
}

fn obsidian_primary_btn(
    ui: &mut egui::Ui,
    icon: WispIcon,
    label: &str,
    height: f32,
) -> egui::Response {
    let font = FontId::proportional(11.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_WHITE);
    let icon_sz = 12.0_f32;
    let gap = 5.0;
    let pad_x = 11.0;
    let content_w = icon_sz + gap + galley.size().x;
    let w = (content_w + pad_x * 2.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let (fill, border, fg) = if !enabled {
            (BG_SURFACE, BORDER_GRID, TEXT_LABEL)
        } else if hovered {
            (INDIGO_SOLID_HOVER, INDIGO_BORDER, TEXT_WHITE)
        } else {
            (INDIGO_SOLID, INDIGO_BORDER, TEXT_WHITE)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        let start_x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        paint_icon_centered(
            p,
            ui.ctx(),
            pos2(start_x + icon_sz * 0.5, cy),
            icon_sz,
            icon,
            IconFill::Solid(fg),
        );
        p.text(
            pos2(start_x + icon_sz + gap, cy),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    }
    resp
}

fn obsidian_mini_toggle(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    tone: SegmentTone,
    subtle_indicator: bool,
    min_w: f32,
    height: f32,
) -> egui::Response {
    let font = FontId::monospace(9.0);
    let text_w = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_WHITE)
        .size()
        .x;
    let w = (text_w + 8.0).ceil().max(min_w);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let enabled = ui.is_enabled();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let (fill, border, fg) = if !enabled {
            (BG_OBSIDIAN, BORDER_GRID, Color32::from_rgb(66, 66, 82))
        } else if active {
            tone.colors()
        } else if subtle_indicator {
            (Color32::from_rgb(16, 28, 24), EMERALD_BORDER, EMERALD)
        } else if hovered {
            (Color32::from_rgb(20, 20, 30), INDIGO_BORDER, TEXT_WHITE)
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_LABEL)
        };
        p.rect(
            rect,
            CornerRadius::ZERO,
            fill,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        p.text(rect.center(), egui::Align2::CENTER_CENTER, label, font, fg);
    }
    resp
}

struct SegmentedResp {
    changed: bool,
    resp: egui::Response,
}

impl SegmentedResp {
    fn on_hover_text(self, text: &str) -> bool {
        let _ = self.resp.on_hover_text(text);
        self.changed
    }
}

/// Architectural `0 px` square matte obsidian segmented bar.
fn obsidian_segmented_pair(
    ui: &mut egui::Ui,
    selected: &mut usize,
    items: &[(&str, SegmentTone)],
    height: f32,
) -> SegmentedResp {
    let mut changed = false;
    let font = FontId::proportional(10.5);
    let pad_x = 12.0_f32;
    let widths: Vec<f32> = items
        .iter()
        .map(|(lbl, _)| {
            let tw = ui.fonts(|f| {
                f.layout_no_wrap((*lbl).to_string(), font.clone(), TEXT_WHITE)
                    .size()
                    .x
            });
            (tw + pad_x).ceil().max(34.0)
        })
        .collect();
    let total_w: f32 = widths.iter().sum();

    let (group_rect, group_resp) = ui.allocate_exact_size(vec2(total_w, height), Sense::hover());
    let mut seg_rects = Vec::with_capacity(items.len());
    let mut x = group_rect.left();
    for &w in &widths {
        seg_rects.push(Rect::from_min_max(
            pos2(x, group_rect.top()),
            pos2(x + w, group_rect.bottom()),
        ));
        x += w;
    }

    let mut hovered_idx = None;
    for (i, &seg_rect) in seg_rects.iter().enumerate() {
        let r = ui
            .interact(seg_rect, group_resp.id.with(i), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if r.hovered() {
            hovered_idx = Some(i);
        }
        if r.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
    }

    if ui.is_rect_visible(group_rect) {
        let p = ui.painter();
        p.rect_filled(group_rect, CornerRadius::ZERO, BG_OBSIDIAN);
        for (i, &seg_rect) in seg_rects.iter().enumerate() {
            if *selected != i && hovered_idx == Some(i) {
                p.rect_filled(seg_rect, CornerRadius::ZERO, Color32::from_rgb(18, 18, 26));
            }
            if i > 0 {
                p.line_segment(
                    [
                        pos2(seg_rect.left(), group_rect.top()),
                        pos2(seg_rect.left(), group_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            }
        }
        p.rect_stroke(
            group_rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
        for (i, &(label, tone)) in items.iter().enumerate() {
            let seg_rect = seg_rects[i];
            let active = *selected == i;
            let text_col = if active {
                let (fill, border, fg) = tone.colors();
                p.rect(
                    seg_rect,
                    CornerRadius::ZERO,
                    fill,
                    Stroke::new(1.0_f32, border),
                    egui::StrokeKind::Inside,
                );
                fg
            } else if hovered_idx == Some(i) {
                TEXT_SECONDARY
            } else {
                TEXT_LABEL
            };
            p.text(
                seg_rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                font.clone(),
                text_col,
            );
        }
    }

    SegmentedResp {
        changed,
        resp: group_resp,
    }
}

struct FaderOutput {
    changed: bool,
    drag_started: bool,
    drag_stopped: bool,
    reset_clicked: bool,
}

#[allow(clippy::too_many_arguments)]
fn paint_obsidian_fader(
    ui: &mut egui::Ui,
    id: egui::Id,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    default_val: f32,
    bipolar: bool,
    accent: Color32,
    width: f32,
    height: f32,
    tooltip: &str,
) -> FaderOutput {
    let min_v = *range.start();
    let max_v = *range.end();
    let span = (max_v - min_v).max(1e-4);

    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let resp = ui
        .interact(rect, id, Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);

    let track_pad = 3.0;
    let track_left = rect.left() + track_pad;
    let track_right = (rect.right() - track_pad).max(track_left + 1.0);
    let track_w = track_right - track_left;

    let mut out = FaderOutput {
        changed: false,
        drag_started: resp.drag_started(),
        drag_stopped: resp.drag_stopped(),
        reset_clicked: false,
    };

    if resp.double_clicked() {
        if (*value - default_val).abs() > 1e-3 {
            *value = default_val;
            out.changed = true;
            out.reset_clicked = true;
        }
    } else if resp.dragged() {
        let shift = ui.input(|i| i.modifiers.shift);
        if shift {
            let dx = resp.drag_delta().x;
            let next = (*value + (dx / track_w) * span * 0.2).clamp(min_v, max_v);
            if (next - *value).abs() > 1e-4 {
                *value = next;
                out.changed = true;
            }
        } else if let Some(pt) = resp.interact_pointer_pos() {
            let frac = ((pt.x - track_left) / track_w).clamp(0.0, 1.0);
            let mut next = min_v + frac * span;
            if ((next - default_val).abs() / span) < 0.022 {
                next = default_val;
            }
            if (next - *value).abs() > 1e-4 {
                *value = next;
                out.changed = true;
            }
        }
    } else if resp.clicked()
        && let Some(pt) = resp.interact_pointer_pos()
    {
        let frac = ((pt.x - track_left) / track_w).clamp(0.0, 1.0);
        let next = min_v + frac * span;
        if (next - *value).abs() > 1e-4 {
            *value = next;
            out.changed = true;
        }
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let cy = rect.center().y;
        let rail = Rect::from_min_max(pos2(track_left, cy - 2.5), pos2(track_right, cy + 2.5));
        p.rect(
            rail,
            CornerRadius::ZERO,
            Color32::from_rgb(15, 15, 22),
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );

        let val_frac = ((*value - min_v) / span).clamp(0.0, 1.0);
        let def_frac = ((default_val - min_v) / span).clamp(0.0, 1.0);
        let val_x = track_left + val_frac * track_w;
        let def_x = track_left + def_frac * track_w;

        let (fill_x0, fill_x1) = if bipolar {
            (def_x.min(val_x), def_x.max(val_x))
        } else {
            (track_left, val_x)
        };
        if fill_x1 - fill_x0 > 0.5 {
            p.rect_filled(
                Rect::from_min_max(
                    pos2(fill_x0, rail.top() + 1.0),
                    pos2(fill_x1, rail.bottom() - 1.0),
                ),
                CornerRadius::ZERO,
                accent,
            );
        }

        p.line_segment(
            [
                pos2(def_x, rail.top() - 2.5),
                pos2(def_x, rail.bottom() + 2.5),
            ],
            Stroke::new(1.0_f32, Color32::from_rgb(92, 92, 114)),
        );

        let thumb_h = if resp.hovered() || resp.dragged() {
            13.0
        } else {
            11.0
        };
        let thumb = Rect::from_center_size(pos2(val_x, cy), vec2(5.0, thumb_h));
        p.rect(
            thumb,
            CornerRadius::ZERO,
            if resp.dragged() { accent } else { TEXT_WHITE },
            Stroke::new(1.0_f32, BG_OBSIDIAN),
            egui::StrokeKind::Inside,
        );
    }

    out
}

fn paint_timeline_ruler(
    p: &egui::Painter,
    rect: Rect,
    vis_start_s: f32,
    vis_end_s: f32,
    playhead_secs: f32,
    trim_span: Option<(f32, f32)>,
    visible_bookmarks: &[(f32, BookmarkMarkerTone)],
) {
    let w = rect.width().max(1.0);
    let span = (vis_end_s - vis_start_s).max(0.05);
    let major_step = major_time_step(span, w);
    let minor_step = major_step * 0.5;
    let to_x = |t: f32| rect.left() + ((t - vis_start_s) / span) * w;

    if let Some((t0, t1)) = trim_span {
        let x0 = to_x(t0).clamp(rect.left(), rect.right());
        let x1 = to_x(t1).clamp(rect.left(), rect.right());
        if x1 > x0 {
            p.rect_filled(
                Rect::from_min_max(pos2(x0, rect.top()), pos2(x1, rect.bottom())),
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(52, 211, 153, 24),
            );
        }
    }

    let first_tick = (vis_start_s / minor_step).floor() * minor_step;
    let mut t = first_tick.max(0.0);
    let mut guard = 0_usize;
    while t <= vis_end_s + 0.001 && guard < 256 {
        guard += 1;
        let x = to_x(t);
        if x >= rect.left() - 1.0 && x <= rect.right() + 1.0 {
            let is_major = ((t / major_step).round() * major_step - t).abs() < 0.015;
            if is_major {
                p.line_segment(
                    [pos2(x, rect.bottom() - 7.0), pos2(x, rect.bottom())],
                    Stroke::new(1.0_f32, Color32::from_rgb(76, 76, 98)),
                );
                let label = if major_step < 1.0 {
                    format_mm_ss_tenths(t)
                } else {
                    format_mm_ss(t.round() as u16)
                };
                if x + 36.0 <= rect.right() {
                    p.text(
                        pos2(x + 3.0, rect.top() + 3.0),
                        egui::Align2::LEFT_TOP,
                        label,
                        FontId::monospace(8.5),
                        TEXT_LABEL,
                    );
                }
            } else {
                p.line_segment(
                    [pos2(x, rect.bottom() - 4.0), pos2(x, rect.bottom())],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            }
        }
        t += minor_step;
    }

    for &(offset_s, tone) in visible_bookmarks {
        let bx = to_x(offset_s);
        if bx < rect.left() || bx > rect.right() {
            continue;
        }
        let col = match tone {
            BookmarkMarkerTone::Death => CRIMSON_BORDER,
            BookmarkMarkerTone::Kill => EMERALD,
            BookmarkMarkerTone::Other => AMBER,
        };
        p.rect_filled(
            Rect::from_min_size(pos2(bx - 1.5, rect.top() + 1.0), vec2(3.0, 4.0)),
            CornerRadius::ZERO,
            col,
        );
    }

    if playhead_secs >= vis_start_s && playhead_secs <= vis_end_s {
        let px = to_x(playhead_secs);
        p.rect_filled(
            Rect::from_center_size(pos2(px, rect.bottom() - 4.0), vec2(7.0, 6.0)),
            CornerRadius::ZERO,
            TEXT_WHITE,
        );
        p.line_segment(
            [pos2(px, rect.top()), pos2(px, rect.bottom())],
            Stroke::new(1.5_f32, TEXT_WHITE),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn build_waveform_bars_mesh(
    rect: Rect,
    wf: &TrackWaveformData,
    gain: &RemixTrackGain,
    visual_scale: f32,
    dimmed: bool,
    accent: Color32,
    duration_secs: f32,
    vis_start_s: f32,
    vis_end_s: f32,
) -> egui::Mesh {
    let mut mesh = egui::Mesh::default();
    let bins = wf.peaks.len();
    if bins == 0 || duration_secs <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return mesh;
    }
    let cy = rect.center().y;
    let w = rect.width().max(1.0);
    let span = (vis_end_s - vis_start_s).max(0.05);
    let half_h = (rect.height() * 0.5 - 3.0).max(4.0);
    let to_x = |t: f32| rect.left() + ((t - vis_start_s) / span) * w;

    let bin_dur = duration_secs / bins as f32;
    let bar_stride = (bin_dur / span) * w;
    let bar_w = (bar_stride - 0.6).clamp(1.0, 6.0);
    let peak_col = if dimmed {
        Color32::from_rgba_unmultiplied(120, 120, 142, 34)
    } else {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 88)
    };
    let rms_col = if dimmed {
        Color32::from_rgba_unmultiplied(136, 136, 156, 74)
    } else {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 215)
    };
    let delay_s = f32::from(gain.delay_ms) / 1000.0;

    let first_i = (((vis_start_s - delay_s) / bin_dur - 1.5).floor().max(0.0) as usize).min(bins);
    let end_i = (((vis_end_s - delay_s) / bin_dur + 1.5).ceil().max(0.0) as usize).min(bins);
    let est_bars = end_i.saturating_sub(first_i);
    mesh.vertices.reserve(est_bars * 8);
    mesh.indices.reserve(est_bars * 12);

    for i in first_i..end_i {
        let t_secs = (i as f32 + 0.5) * bin_dur + delay_s;
        if t_secs < vis_start_s - bin_dur || t_secs > vis_end_s + bin_dur {
            continue;
        }
        let x = to_x(t_secs) - bar_w * 0.5;
        if x + bar_w < rect.left() || x > rect.right() {
            continue;
        }
        let reg_mul = if dimmed {
            1.0
        } else {
            gain.region_gain_at(f64::from(t_secs))
        };
        let raw_pk = wf.peaks[i] * visual_scale * reg_mul;
        if !raw_pk.is_finite() {
            continue;
        }
        let raw_rm = wf.rms.get(i).copied().unwrap_or(0.0) * visual_scale * reg_mul;
        let pk_amp = raw_pk.min(1.0);
        let rm_amp = if raw_rm.is_finite() {
            raw_rm.min(pk_amp)
        } else {
            0.0
        };
        if pk_amp < 0.004 {
            continue;
        }
        let x0 = x.max(rect.left());
        let x1 = (x + bar_w).min(rect.right());
        if x1 <= x0 {
            continue;
        }
        let pk_h = (pk_amp * half_h).max(1.0);
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(x0, cy - pk_h), pos2(x1, cy + pk_h)),
            peak_col,
        );
        let rm_h = (rm_amp * half_h).max(1.0);
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(x0, cy - rm_h), pos2(x1, cy + rm_h)),
            rms_col,
        );
        if !dimmed && raw_pk > 0.99 {
            let clip_col = if raw_pk > 1.15 { RED } else { AMBER };
            mesh.add_colored_rect(
                Rect::from_min_max(pos2(x0, cy - pk_h), pos2(x1, cy - pk_h + 2.0)),
                clip_col,
            );
            mesh.add_colored_rect(
                Rect::from_min_max(pos2(x0, cy + pk_h - 2.0), pos2(x1, cy + pk_h)),
                clip_col,
            );
        }
    }

    mesh
}

#[allow(clippy::too_many_arguments)]
fn paint_track_waveform_lane(
    p: &egui::Painter,
    rect: Rect,
    waveform: Option<&TrackWaveformData>,
    waveforms_rev: u64,
    mesh_cache_slot: &mut Option<CachedTrackWaveformMesh>,
    mesh_rebuilds: &mut u64,
    loading: bool,
    gain: &RemixTrackGain,
    effective_scale: f32,
    dimmed: bool,
    selected: bool,
    accent: Color32,
    duration_secs: f32,
    vis_start_s: f32,
    vis_end_s: f32,
    major_step: f32,
    playhead_secs: f32,
    trim_span: Option<(f32, f32)>,
    visible_bookmarks: &[(f32, BookmarkMarkerTone)],
    fade_in_secs: f32,
    fade_out_secs: f32,
    show_fade_handles: bool,
    selection: Option<TrackTimeSelection>,
    hovered_secs: Option<f32>,
) {
    let bg = if selected {
        Color32::from_rgb(15, 15, 22)
    } else if dimmed {
        Color32::from_rgb(8, 8, 10)
    } else {
        Color32::from_rgb(11, 11, 15)
    };
    p.rect_filled(rect, CornerRadius::ZERO, bg);

    let cy = rect.center().y;
    let w = rect.width().max(1.0);
    let span = (vis_end_s - vis_start_s).max(0.05);
    let to_x = |t: f32| rect.left() + ((t - vis_start_s) / span) * w;

    // Ruler-aligned vertical time gridlines (authentic DAW grid, zero dot-noise)
    let first_grid = (vis_start_s / major_step).ceil() * major_step;
    let mut gt = first_grid.max(0.0);
    let mut guard = 0_usize;
    while gt <= vis_end_s && guard < 128 {
        guard += 1;
        let gx = to_x(gt);
        if gx > rect.left() + 1.0 && gx < rect.right() - 1.0 {
            p.line_segment(
                [pos2(gx, rect.top()), pos2(gx, rect.bottom())],
                Stroke::new(1.0_f32, Color32::from_rgb(19, 19, 27)),
            );
        }
        gt += major_step;
    }

    // Center zero-crossing axis
    p.line_segment(
        [pos2(rect.left(), cy), pos2(rect.right(), cy)],
        Stroke::new(1.0_f32, Color32::from_rgb(25, 25, 35)),
    );

    // Event guide hairlines (pre-classified once per frame outside track loop)
    for &(offset_s, tone) in visible_bookmarks {
        let bx = to_x(offset_s);
        if bx < rect.left() || bx > rect.right() {
            continue;
        }
        let col = match tone {
            BookmarkMarkerTone::Death => Color32::from_rgba_unmultiplied(220, 38, 38, 52),
            BookmarkMarkerTone::Kill => Color32::from_rgba_unmultiplied(52, 211, 153, 52),
            BookmarkMarkerTone::Other => Color32::from_rgba_unmultiplied(251, 191, 36, 48),
        };
        p.line_segment(
            [pos2(bx, rect.top()), pos2(bx, rect.bottom())],
            Stroke::new(1.0_f32, col),
        );
    }

    // Waveform bars (cached prebuilt `egui::Mesh`: peak envelope + solid RMS core + clip tips)
    if let Some(wf) = waveform {
        if wf.is_silent {
            *mesh_cache_slot = None;
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No signal",
                FontId::monospace(8.5),
                Color32::from_rgb(76, 76, 94),
            );
        } else if !wf.peaks.is_empty() {
            let visual_scale = if dimmed { 1.0 } else { effective_scale };
            let scalar_key = WaveformMeshScalarKey {
                waveform_rev: waveforms_rev,
                peaks_ptr: wf.peaks.as_ptr() as usize,
                peaks_len: wf.peaks.len(),
                rms_ptr: wf.rms.as_ptr() as usize,
                rms_len: wf.rms.len(),
                data_fp: waveform_data_fingerprint(wf),
                width_bits: rect.width().to_bits(),
                height_bits: rect.height().to_bits(),
                duration_bits: duration_secs.to_bits(),
                vis_start_bits: vis_start_s.to_bits(),
                vis_end_bits: vis_end_s.to_bits(),
                visual_scale_bits: visual_scale.to_bits(),
                delay_ms: gain.delay_ms,
                dimmed,
                accent,
            };

            let hit = mesh_cache_slot.as_mut().and_then(|entry| {
                if entry.key == scalar_key && regions_match_cached(&entry.regions, &gain.regions) {
                    if entry.origin != rect.min {
                        let delta = rect.min - entry.origin;
                        Arc::make_mut(&mut entry.mesh).translate(delta);
                        entry.origin = rect.min;
                    }
                    Some(Arc::clone(&entry.mesh))
                } else {
                    None
                }
            });

            let mesh = if let Some(cached_mesh) = hit {
                cached_mesh
            } else {
                let built = Arc::new(build_waveform_bars_mesh(
                    rect,
                    wf,
                    gain,
                    visual_scale,
                    dimmed,
                    accent,
                    duration_secs,
                    vis_start_s,
                    vis_end_s,
                ));
                let regions_key = gain
                    .regions
                    .iter()
                    .map(|r| {
                        (
                            r.start_secs.to_bits(),
                            r.end_secs.to_bits(),
                            r.gain.to_bits(),
                        )
                    })
                    .collect();
                *mesh_cache_slot = Some(CachedTrackWaveformMesh {
                    key: scalar_key,
                    regions: regions_key,
                    origin: rect.min,
                    mesh: Arc::clone(&built),
                });
                *mesh_rebuilds = mesh_rebuilds.saturating_add(1);
                built
            };

            if !mesh.indices.is_empty() {
                p.add(egui::Shape::Mesh(mesh));
            }
        }
    } else if loading {
        *mesh_cache_slot = None;
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Scanning waveform...",
            FontId::monospace(8.5),
            TEXT_LABEL,
        );
    }

    // Committed Cut / Duck regions
    for reg in &gain.regions {
        let hovered = hovered_secs.is_some_and(|ht| ht >= reg.start_secs && ht <= reg.end_secs);
        paint_region_band(
            p,
            rect,
            reg.start_secs,
            reg.end_secs,
            reg.is_cut(),
            vis_start_s,
            vis_end_s,
            hovered,
        );
    }

    // Active dragged Time-Range Selection highlight
    if let Some(sel) = selection
        && sel.span_secs() >= 0.02
    {
        let (s0, s1) = sel.ordered();
        let x0 = to_x(s0).clamp(rect.left(), rect.right());
        let x1 = to_x(s1).clamp(rect.left(), rect.right());
        if x1 > x0 + 1.0 {
            let sr = Rect::from_min_max(pos2(x0, rect.top() + 1.0), pos2(x1, rect.bottom() - 1.0));
            p.rect_filled(
                sr,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(112, 116, 255, 48),
            );
            p.rect_stroke(
                sr,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, INDIGO_BORDER),
                egui::StrokeKind::Inside,
            );
            if sr.width() >= 52.0 {
                p.text(
                    pos2(sr.center().x, sr.top() + 8.0),
                    egui::Align2::CENTER_CENTER,
                    format!("{:.1}s", sel.span_secs()),
                    FontId::monospace(8.5),
                    TEXT_WHITE,
                );
            }
        }
    }

    // Master Fade-In & Fade-Out envelope ramp lines + top-row draggable corner handles
    if fade_in_secs > 0.05 {
        let x0 = to_x(0.0);
        let x1 = to_x(fade_in_secs);
        if x1 > rect.left() && x0 < rect.right() {
            p.line_segment(
                [
                    pos2(x0.clamp(rect.left(), rect.right()), rect.bottom() - 1.0),
                    pos2(x1.clamp(rect.left(), rect.right()), rect.top() + 1.0),
                ],
                Stroke::new(1.3_f32, Color32::from_rgba_unmultiplied(129, 140, 248, 195)),
            );
        }
    }
    if fade_out_secs > 0.05 {
        let x0 = to_x((duration_secs - fade_out_secs).max(0.0));
        let x1 = to_x(duration_secs);
        if x1 > rect.left() && x0 < rect.right() {
            p.line_segment(
                [
                    pos2(x0.clamp(rect.left(), rect.right()), rect.top() + 1.0),
                    pos2(x1.clamp(rect.left(), rect.right()), rect.bottom() - 1.0),
                ],
                Stroke::new(1.3_f32, Color32::from_rgba_unmultiplied(129, 140, 248, 195)),
            );
        }
    }
    if show_fade_handles {
        let fi_x = to_x(fade_in_secs);
        if fi_x >= rect.left() - 2.0 && fi_x <= rect.right() + 2.0 {
            let h = Rect::from_min_size(
                pos2(
                    fi_x.clamp(rect.left(), rect.right() - 7.0),
                    rect.top() + 1.0,
                ),
                vec2(7.0, 7.0),
            );
            p.rect(
                h,
                CornerRadius::ZERO,
                if fade_in_secs > 0.05 {
                    INDIGO_BORDER
                } else {
                    Color32::from_rgb(84, 84, 108)
                },
                Stroke::new(1.0_f32, BG_OBSIDIAN),
                egui::StrokeKind::Inside,
            );
        }
        let fo_x = to_x((duration_secs - fade_out_secs).max(0.0));
        if fo_x >= rect.left() - 2.0 && fo_x <= rect.right() + 2.0 {
            let h = Rect::from_min_size(
                pos2(
                    (fo_x - 7.0).clamp(rect.left(), rect.right() - 7.0),
                    rect.top() + 1.0,
                ),
                vec2(7.0, 7.0),
            );
            p.rect(
                h,
                CornerRadius::ZERO,
                if fade_out_secs > 0.05 {
                    INDIGO_BORDER
                } else {
                    Color32::from_rgb(84, 84, 108)
                },
                Stroke::new(1.0_f32, BG_OBSIDIAN),
                egui::StrokeKind::Inside,
            );
        }
    }

    // Dim portions outside active Trim [IN..OUT] range
    if let Some((t0, t1)) = trim_span {
        let x0 = to_x(t0).clamp(rect.left(), rect.right());
        let x1 = to_x(t1).clamp(rect.left(), rect.right());
        let mask = Color32::from_rgba_unmultiplied(6, 6, 9, 155);
        if x0 > rect.left() {
            p.rect_filled(
                Rect::from_min_max(rect.min, pos2(x0, rect.bottom())),
                CornerRadius::ZERO,
                mask,
            );
        }
        if x1 < rect.right() {
            p.rect_filled(
                Rect::from_min_max(pos2(x1, rect.top()), rect.max),
                CornerRadius::ZERO,
                mask,
            );
        }
    }

    // Synchronized vertical playhead needle
    if playhead_secs >= vis_start_s && playhead_secs <= vis_end_s {
        let px = to_x(playhead_secs);
        p.line_segment(
            [pos2(px, rect.top()), pos2(px, rect.bottom())],
            Stroke::new(1.5_f32, TEXT_WHITE),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_region_band(
    p: &egui::Painter,
    lane: Rect,
    start_secs: f32,
    end_secs: f32,
    is_cut: bool,
    vis_start_s: f32,
    vis_end_s: f32,
    is_hovered: bool,
) {
    if end_secs <= vis_start_s || start_secs >= vis_end_s {
        return;
    }
    let w = lane.width().max(1.0);
    let span = (vis_end_s - vis_start_s).max(0.05);
    let x0 =
        (lane.left() + ((start_secs - vis_start_s) / span) * w).clamp(lane.left(), lane.right());
    let x1 = (lane.left() + ((end_secs - vis_start_s) / span) * w)
        .clamp(lane.left(), lane.right())
        .max(x0 + 2.0);
    let r = Rect::from_min_max(pos2(x0, lane.top() + 1.0), pos2(x1, lane.bottom() - 1.0));
    let (fill, edge, label, txt_col) = if is_cut {
        (
            Color32::from_rgba_unmultiplied(220, 38, 38, if is_hovered { 74 } else { 52 }),
            if is_hovered {
                TEXT_WHITE
            } else {
                CRIMSON_BORDER
            },
            "Cut",
            CRIMSON,
        )
    } else {
        (
            Color32::from_rgba_unmultiplied(217, 119, 6, if is_hovered { 70 } else { 46 }),
            if is_hovered { TEXT_WHITE } else { AMBER_BORDER },
            "-12 dB",
            AMBER,
        )
    };
    p.rect_filled(r, CornerRadius::ZERO, fill);
    p.line_segment([r.left_top(), r.right_top()], Stroke::new(1.2_f32, edge));
    p.line_segment(
        [r.left_bottom(), r.right_bottom()],
        Stroke::new(1.2_f32, edge),
    );
    p.line_segment([r.left_top(), r.left_bottom()], Stroke::new(1.2_f32, edge));
    p.line_segment(
        [r.right_top(), r.right_bottom()],
        Stroke::new(1.2_f32, edge),
    );
    if r.width() >= 34.0 {
        p.text(
            pos2(r.center().x, r.top() + 8.0),
            egui::Align2::CENTER_CENTER,
            label,
            FontId::monospace(8.5),
            txt_col,
        );
    }
}

/// Integrated vertical studio micro-tick VU meter painted directly on the right edge of each
/// track header right next to its fader (Logic / Ableton / Fairlight layout).
fn paint_vertical_track_vu(
    p: &egui::Painter,
    rect: Rect,
    meter: &TrackMeterBallistics,
    dimmed: bool,
) {
    const TICKS: usize = 8;
    let gap = 1.5_f32;
    let tick_h = ((rect.height() - gap * (TICKS - 1) as f32) / TICKS as f32).max(2.0);
    let frac = db_to_meter_frac(meter.display_db);
    let hold = db_to_meter_frac(meter.peak_hold_db);
    let lit = ((frac * TICKS as f32).round() as usize).min(TICKS);
    let hold_idx = if hold > 0.02 {
        Some(((hold * (TICKS - 1) as f32).round() as usize).min(TICKS - 1))
    } else {
        None
    };
    let unlit = Color32::from_rgb(20, 20, 30);

    for i in 0..TICKS {
        // Bottom-to-top stacking (`i = 0` is bottom quiet tick, `i = TICKS-1` is 0 dB top clip tick)
        let y_bot = rect.bottom() - (i as f32) * (tick_h + gap);
        let r = Rect::from_min_max(pos2(rect.left(), y_bot - tick_h), pos2(rect.right(), y_bot));
        let u = i as f32 / (TICKS as f32);
        let col = if i < lit {
            if dimmed {
                Color32::from_rgb(56, 56, 72)
            } else if u >= 0.87 {
                RED
            } else if u >= 0.72 {
                AMBER
            } else if u >= 0.35 {
                EMERALD
            } else {
                INDIGO_BORDER
            }
        } else if hold_idx == Some(i) && !dimmed {
            if u >= 0.87 {
                RED
            } else if u >= 0.72 {
                AMBER
            } else {
                TEXT_WHITE
            }
        } else {
            unlit
        };
        p.rect_filled(r, CornerRadius::ZERO, col);
    }
}

fn paint_micro_tick_bar(
    p: &egui::Painter,
    rect: Rect,
    level_frac: f32,
    peak_hold_frac: f32,
    ticks: usize,
    muted_style: bool,
) {
    if ticks == 0 {
        return;
    }
    let gap = 1.5_f32;
    let tick_w = ((rect.width() - gap * (ticks.saturating_sub(1) as f32)) / ticks as f32).max(1.5);
    let lit = ((level_frac.clamp(0.0, 1.0) * ticks as f32).round() as usize).min(ticks);
    let hold_idx = if peak_hold_frac > 0.02 {
        Some(
            ((peak_hold_frac.clamp(0.0, 1.0) * (ticks - 1) as f32).round() as usize).min(ticks - 1),
        )
    } else {
        None
    };
    let unlit = Color32::from_rgb(20, 20, 30);

    for i in 0..ticks {
        let x0 = rect.left() + (i as f32) * (tick_w + gap);
        let r = Rect::from_min_size(pos2(x0, rect.top()), vec2(tick_w, rect.height()));
        let u = i as f32 / (ticks.max(1) as f32);
        let col = if i < lit {
            if muted_style {
                Color32::from_rgb(56, 56, 72)
            } else if u >= 0.92 {
                RED
            } else if u >= 0.78 {
                AMBER
            } else if u >= 0.42 {
                EMERALD
            } else {
                INDIGO_BORDER
            }
        } else if hold_idx == Some(i) && !muted_style {
            if u >= 0.92 {
                RED
            } else if u >= 0.78 {
                AMBER
            } else {
                TEXT_WHITE
            }
        } else {
            unlit
        };
        p.rect_filled(r, CornerRadius::ZERO, col);
    }
}

fn paint_master_stereo_vu(
    p: &egui::Painter,
    rect: Rect,
    left: &TrackMeterBallistics,
    right: &TrackMeterBallistics,
    bypass_original: bool,
) {
    let label_w = 13.0;
    let db_w = 38.0;
    let bar_left = rect.left() + label_w;
    let bar_right = (rect.right() - db_w).max(bar_left + 40.0);

    for (idx, (ch_lbl, meter)) in [("L", left), ("R", right)].iter().enumerate() {
        let row_y = if idx == 0 {
            rect.top() + 3.0
        } else {
            rect.top() + 14.0
        };
        p.text(
            pos2(rect.left(), row_y + 3.5),
            egui::Align2::LEFT_CENTER,
            *ch_lbl,
            FontId::monospace(8.5),
            if bypass_original { AMBER } else { TEXT_LABEL },
        );
        let bar = Rect::from_min_max(pos2(bar_left, row_y), pos2(bar_right, row_y + 7.0));
        paint_micro_tick_bar(
            p,
            bar,
            db_to_meter_frac(meter.display_db),
            db_to_meter_frac(meter.peak_hold_db),
            20,
            false,
        );
        let txt = if meter.display_db <= -60.0 {
            "—".to_string()
        } else {
            format!("{:.0} dB", meter.display_db)
        };
        p.text(
            pos2(rect.right(), row_y + 3.5),
            egui::Align2::RIGHT_CENTER,
            txt,
            FontId::monospace(8.5),
            if meter.display_db >= -1.5 {
                RED
            } else if meter.display_db >= -6.0 {
                AMBER
            } else {
                TEXT_SECONDARY
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_7track_probe() -> ClipRemixProbe {
        let mk =
            |index: usize, label: &str, cat: AudioTrackCategory, agg: bool| ClipAudioTrackInfo {
                index,
                label: label.to_string(),
                category: Some(cat),
                sample_rate: 48_000,
                channels: 2,
                duration_secs: 30.0,
                confidence: Some(SourceConfidence::IsolatedVerified),
                is_aggregate: agg,
            };
        ClipRemixProbe {
            tracks: vec![
                mk(0, "MasterMix", AudioTrackCategory::MasterMix, true),
                mk(1, "DesktopAll", AudioTrackCategory::DesktopAll, true),
                mk(2, "Game", AudioTrackCategory::Game, false),
                mk(3, "VoiceChat", AudioTrackCategory::VoiceChat, false),
                mk(4, "Browsers", AudioTrackCategory::Browsers, false),
                mk(5, "Music", AudioTrackCategory::Music, false),
                mk(6, "Microphone", AudioTrackCategory::Microphone, false),
            ],
            manifest: None,
            uncategorized_in_desktop: true,
            uncategorized_processes: vec!["soundboard.exe".to_string()],
        }
    }

    fn sample_waveforms() -> ClipAudioWaveforms {
        let mk = |label: &str, peak: f32, silent: bool| TrackWaveformData {
            label: label.to_string(),
            peaks: vec![peak; 160],
            rms: vec![peak * 0.5; 160],
            peak_db: if silent { -120.0 } else { -8.0 },
            rms_db: if silent { -120.0 } else { -16.0 },
            is_silent: silent,
            duration_secs: 30.0,
        };
        ClipAudioWaveforms {
            duration_secs: 30.0,
            tracks: vec![
                mk("Game", 0.55, false),
                mk("VoiceChat", 0.38, false),
                mk("Browsers", 0.0, true),
                mk("Music", 0.30, false),
                mk("Microphone", 0.65, false),
            ],
        }
    }

    #[test]
    fn daw_range_selection_zoom_presets_and_undo_redo_work() {
        let mut panel = RemixPanelState::from_probe(
            PathBuf::from("clip.mp4"),
            sample_7track_probe(),
            Some(sample_waveforms()),
        );
        assert_eq!(panel.config.tracks.len(), 5);
        assert!(!panel.config.has_custom_edits());

        // Range selection commits cleanly to a track Cut region with Undo support
        panel.selection = Some(TrackTimeSelection {
            track_idx: 1,
            start_secs: 8.0,
            end_secs: 5.0, // reversed drag must normalize cleanly
        });
        assert!(panel.apply_selection_region(0.0));
        assert!(panel.selection.is_none());
        assert_eq!(panel.config.tracks[1].regions.len(), 1);
        assert!((panel.config.tracks[1].regions[0].start_secs - 5.0).abs() < 1e-4);
        assert!((panel.config.tracks[1].regions[0].end_secs - 8.0).abs() < 1e-4);
        assert!(panel.undo());
        assert!(panel.config.tracks[1].regions.is_empty());

        // Zooming around anchor 0.5 keeps 0.5 inside the visible window
        panel.set_zoom_around(4.0, 0.5);
        let (vs, ve) = panel.visible_window_secs(30.0);
        assert!(vs <= 15.0 && ve >= 15.0);
        assert!((ve - vs - 7.5).abs() < 0.05);

        // Presets + Undo / Redo + custom FX/region clearing preset highlight
        panel.apply_preset(RemixQuickPreset::CutVoice);
        assert_eq!(panel.active_preset(), Some(RemixQuickPreset::CutVoice));
        panel.config.tracks[4].hpf_enabled = true;
        assert_eq!(panel.active_preset(), None);
        panel.config.tracks[4].hpf_enabled = false;
        assert_eq!(panel.active_preset(), Some(RemixQuickPreset::CutVoice));

        panel.apply_preset(RemixQuickPreset::VoiceFocus);
        assert_eq!(panel.active_preset(), Some(RemixQuickPreset::VoiceFocus));
        assert!(panel.undo());
        assert_eq!(panel.active_preset(), Some(RemixQuickPreset::CutVoice));
        assert!(panel.redo());
        assert_eq!(panel.active_preset(), Some(RemixQuickPreset::VoiceFocus));
        panel.config.master.fade_in_tenths = 5;
        assert_eq!(panel.active_preset(), None);
    }

    #[test]
    fn headless_audio_studio_renders_cleanly_across_inspectors_zoom_and_widths() {
        let ctx = egui::Context::default();
        let mut panel = RemixPanelState::from_probe(
            PathBuf::from("clip.mp4"),
            sample_7track_probe(),
            Some(sample_waveforms()),
        );
        panel.config.tracks[1]
            .regions
            .push(RemixMuteRegion::mute(5.0, 9.0));
        panel.config.tracks[3]
            .regions
            .push(RemixMuteRegion::duck(12.0, 18.0, 0.25));
        panel.selection = Some(TrackTimeSelection {
            track_idx: 0,
            start_secs: 3.0,
            end_secs: 6.5,
        });
        panel.config.master.fade_in_tenths = 10;
        panel.config.master.fade_out_tenths = 15;
        panel.config.master.normalize = RemixNormalizeMode::LoudnessMinus14;
        panel.recompute_normalize_gain();

        let bookmarks = vec![ClipBookmark {
            offset_secs: 6.2,
            label: "R25 DEATH".to_string(),
            created_label: "18:39:35".to_string(),
        }];
        let meters = LiveMixMeterSnapshot {
            tracks: vec![
                replay_core::TrackMeterLevel {
                    label: "Game".into(),
                    peak_db: -6.0,
                    rms_db: -14.0,
                },
                replay_core::TrackMeterLevel {
                    label: "Microphone".into(),
                    peak_db: -3.0,
                    rms_db: -10.0,
                },
            ],
            master_left_db: -3.5,
            master_right_db: -4.0,
            limiter_gr_db: -1.2,
            duck_atten_db: -6.0,
            loading: false,
        };

        for (viewport_w, inspector, zoom) in [
            (1120.0_f32, None, 1.0_f32),
            (1120.0, Some(RemixInspectorTarget::Track(4)), 2.5),
            (1120.0, Some(RemixInspectorTarget::Master), 1.0),
            (560.0, Some(RemixInspectorTarget::Track(4)), 2.0),
        ] {
            panel.inspector = inspector;
            panel.set_zoom_around(zoom, 0.3);
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(viewport_w, 720.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let act = render_audio_remix_editor(
                        ui, &mut panel, 8.4, 30.0, &bookmarks, None, true, false, true, &meters,
                    );
                    assert!(!act.close_panel);
                    assert!(act.request_repaint);
                });
            });
        }

        // Verify modal shortcut blocking suppresses Audio Studio hotkeys (B / Delete).
        panel.config.master.bypass_original = false;
        let regions_before = panel.config.tracks[0].regions.len();
        let key_event = |key: Key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let blocked_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1120.0, 720.0))),
            events: vec![key_event(Key::B), key_event(Key::Delete)],
            ..Default::default()
        };
        let _ = ctx.run(blocked_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let act = render_audio_remix_editor(
                    ui, &mut panel, 8.4, 30.0, &bookmarks, None, true, false, false, &meters,
                );
                assert!(!act.config_changed);
            });
        });
        assert!(!panel.config.master.bypass_original);
        assert_eq!(panel.config.tracks[0].regions.len(), regions_before);

        let allowed_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1120.0, 720.0))),
            events: vec![key_event(Key::B)],
            ..Default::default()
        };
        let _ = ctx.run(allowed_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let act = render_audio_remix_editor(
                    ui, &mut panel, 8.4, 30.0, &bookmarks, None, true, false, true, &meters,
                );
                assert!(act.config_changed);
            });
        });
        assert!(panel.config.master.bypass_original);
    }

    #[test]
    fn waveform_mesh_cache_reuses_across_playhead_and_invalidates_per_lane() {
        assert_eq!(
            classify_bookmark_tone("r12 death [awp]"),
            BookmarkMarkerTone::Death
        );
        assert_eq!(
            classify_bookmark_tone("R4 Kill [HS]"),
            BookmarkMarkerTone::Kill
        );
        assert_eq!(
            classify_bookmark_tone("Manual marker"),
            BookmarkMarkerTone::Other
        );

        let ctx = egui::Context::default();
        let mut panel = RemixPanelState::from_probe(
            PathBuf::from("clip.mp4"),
            sample_7track_probe(),
            Some(sample_waveforms()),
        );
        let bookmarks = vec![
            ClipBookmark {
                offset_secs: 4.0,
                label: "R3 KILL".to_string(),
                created_label: "18:00:00".to_string(),
            },
            ClipBookmark {
                offset_secs: 9.0,
                label: "R7 death".to_string(),
                created_label: "18:01:00".to_string(),
            },
        ];
        let meters = LiveMixMeterSnapshot::default();

        let render_frame = |p: &mut RemixPanelState, playhead: f32, viewport_w: f32| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(viewport_w, 720.0))),
                ..Default::default()
            };
            let out = ctx.run(raw, |c| {
                egui::CentralPanel::default().show(c, |ui| {
                    let _ = render_audio_remix_editor(
                        ui, p, playhead, 30.0, &bookmarks, None, true, false, true, &meters,
                    );
                });
            });
            let _ = ctx.tessellate(out.shapes, out.pixels_per_point);
        };

        // 4 non-silent lanes in `sample_waveforms()` (Browsers is silent).
        render_frame(&mut panel, 1.0, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 4);

        // Advancing playhead across playback frames must never rebuild cached waveform meshes.
        for step in 1..=20 {
            render_frame(&mut panel, 1.0 + step as f32 * 0.5, 1120.0);
        }
        assert_eq!(panel.waveform_mesh_rebuilds, 4);

        // Single-track edits invalidate only that track's lane mesh.
        panel.config.tracks[0]
            .regions
            .push(RemixMuteRegion::duck(4.0, 8.0, 0.25));
        render_frame(&mut panel, 12.0, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 5);

        panel.config.tracks[1].delay_ms = 60;
        render_frame(&mut panel, 12.5, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 6);

        panel.config.tracks[3].muted = true;
        render_frame(&mut panel, 13.0, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 7);

        // Zoom, pan, and lane resize invalidate all 4 non-silent lanes, then settle back to hits.
        panel.set_zoom_around(3.0, 0.4);
        render_frame(&mut panel, 13.5, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 11);

        panel.view_start_frac = 0.2;
        render_frame(&mut panel, 14.0, 1120.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 15);

        render_frame(&mut panel, 14.5, 1440.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 19);

        render_frame(&mut panel, 15.0, 1440.0);
        assert_eq!(panel.waveform_mesh_rebuilds, 19);
    }
}
