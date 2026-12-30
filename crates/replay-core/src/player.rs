//! Decoupled in-app clip video & audio preview player interface shared between `replay-ui`
//! and the native Windows Media Foundation + WASAPI playback backend in `replay-app`.

use std::path::PathBuf;

use crate::audio_routing::{LiveMixMeterSnapshot, RemixMixConfig, RemixTrackGain};
use crate::config::PreviewImage;

/// Zero-copy DXGI shared GPU texture handle (`D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`)
/// produced directly by the hardware DXVA decoder so the D3D11 UI renderer can sample native
/// 1080p/1440p/4K frames at up to 160+ FPS with zero CPU readback or PCIe roundtrips.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SharedGpuTextureFrame {
    /// Process-unique identifier of the owning [`ClipPlayerSession`] so the UI renderer
    /// immediately evicts stale cached textures when switching clips without a blank frame.
    pub session_id: u64,
    /// Process-unique identifier of this shared D3D11 texture slot (prevents cache collisions
    /// if Windows recycles a legacy DXGI `HANDLE` integer value across sessions or resizes).
    pub resource_id: u64,
    /// Legacy DXGI shared resource `HANDLE` (`IDXGIResource::GetSharedHandle`).
    /// Valid while the owning [`ClipPlayerSession`] remains alive.
    pub shared_handle: usize,
    /// Native decoded texture width in pixels.
    pub width: u32,
    /// Native decoded texture height in pixels.
    pub height: u32,
    /// Monotonic frame generation counter bumped on every written GPU frame.
    pub generation: u64,
}

/// Live playback telemetry snapshot polled by the UI while previewing or trimming a clip.
#[derive(Clone, Debug)]
pub struct PlayerSnapshot {
    pub path: PathBuf,
    pub duration_secs: f64,
    pub position_secs: f64,
    pub width: u32,
    pub height: u32,
    pub is_playing: bool,
    pub has_audio: bool,
    pub volume: f32,
    pub muted: bool,
    pub playback_speed: f32,
    pub error: Option<String>,
    pub frame_seq: u64,
}

/// Active handle to a background clip preview player (video + audio).
/// Dropping this handle cleanly stops playback and frees 100% of decoder/audio resources.
pub trait ClipPlayerSession: Send {
    /// Read the current playback state, position, duration, and frame counter.
    fn snapshot(&self) -> PlayerSnapshot;
    /// Return `(frame_seq, frame_pts_secs, image)` for the latest decoded RGBA video frame if newer
    /// than `last_seen_seq`, keeping synced timelines locked to the exact displayed video frame.
    fn take_latest_frame(&self, last_seen_seq: u64) -> Option<(u64, f64, PreviewImage)>;
    /// Enable or disable zero-copy DXGI shared GPU texture output (enabled by the D3D11 UI host;
    /// disabled automatically if `OpenSharedResource` is unsupported on the UI adapter).
    fn set_shared_gpu_enabled(&self, _enabled: bool) {}
    /// Return `(frame_seq, frame_pts_secs, gpu_frame)` for the latest zero-copy GPU texture frame
    /// if newer than `last_seen_seq`.
    fn latest_shared_gpu_frame(
        &self,
        _last_seen_seq: u64,
    ) -> Option<(u64, f64, SharedGpuTextureFrame)> {
        None
    }
    /// Optionally return a consumed frame's RGBA buffer so the decoder can reuse its allocation on
    /// subsequent frames instead of allocating a fresh multi-megabyte `Vec<u8>` every frame.
    fn recycle_frame_buffer(&self, _rgba: Vec<u8>) {}
    /// Start or pause playback.
    fn set_playing(&self, playing: bool);
    /// Seek immediately to `secs` (decodes and displays the target frame even while paused).
    fn seek(&self, secs: f64);
    /// Set playback audio volume (`0.0..=1.0`).
    fn set_volume(&self, volume: f32);
    /// Mute or unmute preview audio.
    fn set_muted(&self, muted: bool);
    /// Optional `[start_secs, end_secs]` loop region (used by Lossless Trimmer cut preview).
    fn set_loop_range(&self, range: Option<(f64, f64)>);
    /// Set playback speed multiplier (`0.25..=2.0`, default `1.0`).
    fn set_playback_speed(&self, speed: f32);
    /// Override playback audio with live multi-track stem mixing (when the Post-Save Audio Mixer
    /// is open), or pass `None` to return to default Track 0 (`MasterMix`) playback.
    fn set_live_mix_gains(&self, _gains: Option<Vec<RemixTrackGain>>) {}
    /// Override playback audio with full live multi-track remix state (per-track DSP, cut/duck
    /// regions, master fades, auto-duck, normalization, and A/B bypass).
    fn set_live_mix_config(&self, config: Option<RemixMixConfig>) {
        self.set_live_mix_gains(config.map(|c| c.tracks));
    }
    /// Poll the latest real-time per-track and master VU meter snapshot during live mix audition.
    fn live_mix_meters(&self) -> LiveMixMeterSnapshot {
        LiveMixMeterSnapshot::default()
    }
}
