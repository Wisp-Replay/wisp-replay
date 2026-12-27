//! Live Wave Link-style multi-submix WASAPI output router & per-app stem bridge (`P3-05`).
//!
//! Strictly lazy and zero-cost when `RoutingMatrixLive::enabled == false` (`0` open WASAPI
//! render clients, `0` extra threads, `0` mutex contention on the per-app capture thread).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use replay_core::{
    AudioTrackCategory, MIXER_CHANNEL_COUNT, MixerChannelId, RoutingMatrixLive, SUBMIX_BUS_COUNT,
    SubmixBus, mix_submix_bus_block,
};
use tracing::{info, warn};
use windows::Win32::Media::Audio::IMMDeviceEnumerator;

use crate::{MIX_TICK_FRAMES, WasapiRenderSink, linear_peak_to_db};

const MAX_BUFFERED_STEM_FRAMES: usize = MIX_TICK_FRAMES * 8; // 80 ms cap per category

/// Shared low-overhead bridge feeding live 10 ms 48 kHz stereo `f32` per-app stems
/// (`Game`, `VoiceChat`, `Browsers`, `Music`) from `SevenTrackPerAppGuard` into the
/// `wasapi-mixer` routing matrix.
///
/// When `active == false` (routing matrix disabled), [`Self::push_category_frame`] returns
/// after a single relaxed atomic load (`0` locks, `0` copies).
#[derive(Debug)]
pub struct PerAppLiveBus {
    active: AtomicBool,
    queues: [Mutex<VecDeque<[f32; 2]>>; 4],
}

impl Default for PerAppLiveBus {
    fn default() -> Self {
        Self::new()
    }
}

impl PerAppLiveBus {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            queues: std::array::from_fn(|_| {
                Mutex::new(VecDeque::with_capacity(MAX_BUFFERED_STEM_FRAMES))
            }),
        }
    }

    pub fn set_active(&self, active: bool) {
        let prev = self.active.swap(active, Ordering::Relaxed);
        if prev && !active {
            self.clear_all();
        }
    }

    pub fn clear_all(&self) {
        for q in &self.queues {
            q.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
    }

    /// Push one 10 ms 48 kHz stereo `f32` frame block for an isolated app category.
    pub fn push_category_frame(&self, category: AudioTrackCategory, frames: &[[f32; 2]]) {
        if !self.active.load(Ordering::Relaxed) || frames.is_empty() {
            return;
        }
        let Some(ch) = MixerChannelId::from_isolated_category(category) else {
            return;
        };
        let mut q = self.queues[ch.index()]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        q.extend(frames.iter().copied());
        if q.len() > MAX_BUFFERED_STEM_FRAMES {
            let drop_n = q.len() - MAX_BUFFERED_STEM_FRAMES;
            q.drain(..drop_n);
        }
    }

    /// Drain up to one 10 ms (`480`-frame) block per isolated app category into `out_bufs`.
    /// Sets `has_audio[idx] = true` for each category that had queued frames.
    pub fn pop_10ms_all(
        &self,
        out_bufs: &mut [[[f32; 2]; MIX_TICK_FRAMES]; 4],
        has_audio: &mut [bool; 4],
    ) {
        for idx in 0..4 {
            let mut q = self.queues[idx]
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if q.is_empty() {
                has_audio[idx] = false;
                continue;
            }
            has_audio[idx] = true;
            let slot_buf = &mut out_bufs[idx];
            for slot in slot_buf.iter_mut() {
                *slot = q.pop_front().unwrap_or([0.0, 0.0]);
            }
        }
    }
}

fn stop_submix_sink(bus: SubmixBus, sink: WasapiRenderSink) {
    sink.stop();
    info!(
        bus = bus.label(),
        device = %sink.device_name,
        "closed live WASAPI submix output bus"
    );
}

/// Thread-local MTA manager owning optional live WASAPI output sinks for `MonitorMix`,
/// `StreamMix`, `VodMix`, and `VoiceMix`.
pub(crate) struct SubmixRenderManager {
    sinks: [Option<WasapiRenderSink>; SUBMIX_BUS_COUNT],
    retry_after: [Instant; SUBMIX_BUS_COUNT],
    mix_scratch: [[f32; 2]; MIX_TICK_FRAMES],
}

impl SubmixRenderManager {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            sinks: std::array::from_fn(|_| None),
            retry_after: [now; SUBMIX_BUS_COUNT],
            mix_scratch: [[0.0, 0.0]; MIX_TICK_FRAMES],
        }
    }

    /// Close all open submix WASAPI render sinks immediately (`0` handles / `0%` CPU).
    pub fn close_all(&mut self) {
        for bus in SubmixBus::ALL {
            if let Some(sink) = self.sinks[bus.index()].take() {
                stop_submix_sink(bus, sink);
            }
        }
    }

    /// Reconcile configured live WASAPI endpoints and mix/render one 10 ms frame block for
    /// `MonitorMix`, `StreamMix`, `VodMix`, and `VoiceMix`.
    ///
    /// Writes live output dBFS levels for indices `1..5` into `submix_db`.
    pub fn process_live_outputs(
        &mut self,
        enumerator: &IMMDeviceEnumerator,
        live: &RoutingMatrixLive,
        endpoints: &[Option<String>; SUBMIX_BUS_COUNT],
        desktop_loopback_id: Option<&str>,
        channels: &[Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT],
        submix_db: &mut [f32; SUBMIX_BUS_COUNT],
    ) {
        if !live.enabled {
            self.close_all();
            return;
        }

        let now = Instant::now();
        for bus in SubmixBus::LIVE_OUTPUT_BUSES {
            let bi = bus.index();
            let want_device = live.bus_enabled[bi]
                .then(|| endpoints[bi].as_deref())
                .flatten()
                .filter(|id| !id.trim().is_empty());

            match want_device {
                None => {
                    if let Some(old) = self.sinks[bi].take() {
                        stop_submix_sink(bus, old);
                    }
                    // Even without a live WASAPI output device bound, still compute silent/virtual
                    // meter if enabled (0 handles) or leave at -96 dB when disabled.
                    if live.bus_enabled[bi] && !live.bus_muted[bi] {
                        let peak =
                            mix_submix_bus_block(live, bus, channels, false, &mut self.mix_scratch);
                        submix_db[bi] = linear_peak_to_db(peak);
                    } else {
                        submix_db[bi] = -96.0;
                    }
                }
                Some(dev_id) => {
                    let need_open = match &self.sinks[bi] {
                        Some(existing) if existing.configured_id == dev_id => false,
                        Some(_) => {
                            if let Some(old) = self.sinks[bi].take() {
                                stop_submix_sink(bus, old);
                            }
                            true
                        }
                        None => true,
                    };
                    if need_open && now >= self.retry_after[bi] {
                        match WasapiRenderSink::open(
                            enumerator,
                            Some(dev_id),
                            "Playback Endpoint",
                            bus.label(),
                        ) {
                            Ok(sink) => self.sinks[bi] = Some(sink),
                            Err(err) => {
                                warn!(
                                    bus = bus.label(),
                                    device_id = dev_id,
                                    error = %err,
                                    "failed to open live submix WASAPI output; retrying in 2s"
                                );
                                self.retry_after[bi] = now + Duration::from_secs(2);
                            }
                        }
                    }

                    // Feedback protection: if a live output bus targets the exact same playback
                    // endpoint Wisp is capturing via desktop loopback, suppress `DesktopOther`
                    // on that bus so loopback can never howl into itself.
                    let suppress_desktop_other = self.sinks[bi].as_ref().is_some_and(|s| {
                        desktop_loopback_id.is_some_and(|did| did == s.resolved_id)
                    });
                    let peak = mix_submix_bus_block(
                        live,
                        bus,
                        channels,
                        suppress_desktop_other,
                        &mut self.mix_scratch,
                    );
                    submix_db[bi] = linear_peak_to_db(peak);

                    if let Some(ref sink) = self.sinks[bi]
                        && !sink.write_48k_stereo(&self.mix_scratch)
                    {
                        warn!(
                            bus = bus.label(),
                            device = %sink.device_name,
                            "live submix WASAPI output invalidated; will reconnect"
                        );
                        if let Some(old) = self.sinks[bi].take() {
                            stop_submix_sink(bus, old);
                        }
                        self.retry_after[bi] = now + Duration::from_secs(2);
                    }
                }
            }
        }
    }
}

impl Drop for SubmixRenderManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_app_live_bus_is_noop_when_inactive_and_bounded_when_active() {
        let bus = PerAppLiveBus::new();
        let tone = vec![[0.5_f32, -0.5]; MIX_TICK_FRAMES];

        // Inactive: pushes are dropped with zero buffering.
        bus.push_category_frame(AudioTrackCategory::Game, &tone);
        let mut out = [[[0.0_f32; 2]; MIX_TICK_FRAMES]; 4];
        let mut has = [false; 4];
        bus.pop_10ms_all(&mut out, &mut has);
        assert_eq!(has, [false; 4]);

        // Active: pushes buffer and bound to MAX_BUFFERED_STEM_FRAMES.
        bus.set_active(true);
        for _ in 0..16 {
            bus.push_category_frame(AudioTrackCategory::Game, &tone);
        }
        bus.push_category_frame(AudioTrackCategory::VoiceChat, &tone);
        bus.pop_10ms_all(&mut out, &mut has);
        assert!(has[MixerChannelId::Game.index()]);
        assert!(has[MixerChannelId::VoiceChat.index()]);
        assert!(!has[MixerChannelId::Browsers.index()]);
        assert!(!has[MixerChannelId::Music.index()]);
        assert!((out[MixerChannelId::Game.index()][0][0] - 0.5).abs() < 1e-5);

        // Turning inactive clears remaining queued audio immediately.
        bus.set_active(false);
        bus.pop_10ms_all(&mut out, &mut has);
        assert_eq!(has, [false; 4]);
    }
}
