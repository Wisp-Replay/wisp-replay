//! Pure-Rust zero-bloat real-time audio DSP effects rack & sidechain auto-ducker (`P3-04`).
//!
//! Operates inline on Wisp's 48 kHz stereo `f32` 10 ms (`480`-frame) audio pipeline with:
//! - **Zero `unsafe` code** and **zero external runtime dependencies**
//! - **Zero allocations and `0%` CPU when disabled** (state is lazily allocated only while enabled)
//! - **6-stage broadcast microphone chain**:
//!   1. 2nd-order Butterworth High-Pass Filter (`60–160 Hz` desk/fan/plosive rumble removal)
//!   2. Smooth Noise Gate & Expander (configurable threshold, floor, attack, hold, release)
//!   3. 5-Band Parametric Biquad EQ (Low Shelf + 3× Peaking + High Shelf; `0 dB` bands bypassed)
//!   4. Split-Band Sidechain De-Esser (unity-gain zero-phase bandpass sibilance reduction)
//!   5. Soft-Knee Broadcast Vocal Compressor (6 dB knee, configurable ratio/attack/release/makeup)
//!   6. "Clipguard-Style" 2 ms Lookahead Brickwall Limiter (prevents clipping on sudden screams)
//! - **Sidechain Auto-Ducker**: smoothly dips desktop/system audio when the microphone speaks.

use std::f64::consts::{PI, SQRT_2};

use replay_core::{AutoDuckConfig, EqBandConfig, MicDspConfig};

use crate::AUDIO_SAMPLE_RATE;

const SAMPLE_RATE_F32: f32 = AUDIO_SAMPLE_RATE as f32;
const SAMPLE_RATE_F64: f64 = AUDIO_SAMPLE_RATE as f64;
/// 2.0 ms lookahead @ 48 kHz for the Clipguard-style brickwall limiter.
const LIMITER_LOOKAHEAD_FRAMES: usize = 96;
/// Minimum speech hold before releasing sidechain auto-ducking (prevents syllable pumping).
const DUCK_HOLD_SAMPLES: u32 = (AUDIO_SAMPLE_RATE * 120) / 1000; // 120 ms

/// Live metering output from one 10 ms DSP rack tick.
#[derive(Clone, Copy, Debug, Default)]
pub struct DspTelemetry {
    /// Combined peak compressor + limiter gain reduction in dB (`<= 0.0`, `0.0` when idle/off).
    pub gain_reduction_db: f32,
}

/// Live metering + gain snapshot from one 10 ms sidechain auto-ducking tick.
#[derive(Clone, Copy, Debug)]
pub struct DuckTelemetry {
    /// Final linear gain (`0.0..=1.0`) at the end of the 10 ms block (`1.0` = no ducking).
    pub end_gain: f32,
    /// Peak attenuation applied during this block in dB (`<= 0.0`, `0.0` = no ducking).
    pub attenuation_db: f32,
}

impl Default for DuckTelemetry {
    fn default() -> Self {
        Self {
            end_gain: 1.0,
            attenuation_db: 0.0,
        }
    }
}

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
fn linear_to_db(lin: f32) -> f32 {
    if lin <= 1e-6 {
        -120.0
    } else {
        20.0 * lin.log10()
    }
}

#[inline]
fn ms_to_one_pole_coeff(ms: f32) -> f32 {
    let samples = (ms.max(0.1) * 0.001) * SAMPLE_RATE_F32;
    (1.0 - (-1.0 / samples).exp()).clamp(1e-5, 1.0)
}

#[inline]
fn flush_denormal(v: f32) -> f32 {
    if v.abs() < 1e-24 || !v.is_finite() {
        0.0
    } else {
        v
    }
}

/// Stereo Direct Form II Transposed biquad filter.
#[derive(Clone, Copy, Debug)]
struct StereoBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; 2],
    z2: [f32; 2],
}

impl Default for StereoBiquad {
    fn default() -> Self {
        Self::identity()
    }
}

impl StereoBiquad {
    const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    fn flush_denormals(&mut self) {
        for ch in 0..2 {
            self.z1[ch] = flush_denormal(self.z1[ch]);
            self.z2[ch] = flush_denormal(self.z2[ch]);
        }
    }

    fn set_normalized(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        let inv_a0 = if a0.abs() > 1e-12 { 1.0 / a0 } else { 1.0 };
        self.b0 = (b0 * inv_a0) as f32;
        self.b1 = (b1 * inv_a0) as f32;
        self.b2 = (b2 * inv_a0) as f32;
        self.a1 = (a1 * inv_a0) as f32;
        self.a2 = (a2 * inv_a0) as f32;
    }

    /// 2nd-order Butterworth High-Pass Filter (`Q = 1 / sqrt(2)`).
    fn set_high_pass(&mut self, cutoff_hz: f64) {
        let f = cutoff_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45);
        let w0 = 2.0 * PI * f / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * (1.0 / SQRT_2));

        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    /// RBJ Low-Shelf EQ filter.
    fn set_low_shelf(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let f = freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45);
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q.clamp(0.25, 8.0));
        let two_sqrt_a_alpha = 2.0 * a_amp.sqrt() * alpha;

        let b0 = a_amp * ((a_amp + 1.0) - (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a_amp * ((a_amp - 1.0) - (a_amp + 1.0) * cos_w0);
        let b2 = a_amp * ((a_amp + 1.0) - (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a_amp + 1.0) + (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a_amp - 1.0) + (a_amp + 1.0) * cos_w0);
        let a2 = (a_amp + 1.0) + (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    /// RBJ Peaking EQ filter.
    fn set_peaking(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let f = freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45);
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.clamp(0.25, 8.0));

        let b0 = 1.0 + alpha * a_amp;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a_amp;
        let a0 = 1.0 + alpha / a_amp;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a_amp;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    /// RBJ High-Shelf EQ filter.
    fn set_high_shelf(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let f = freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45);
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q.clamp(0.25, 8.0));
        let two_sqrt_a_alpha = 2.0 * a_amp.sqrt() * alpha;

        let b0 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a_amp * ((a_amp - 1.0) + (a_amp + 1.0) * cos_w0);
        let b2 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a_amp - 1.0) - (a_amp + 1.0) * cos_w0);
        let a2 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    /// RBJ Constant-0 dB-Peak-Gain Bandpass filter (`H(f0) = 1.0 + 0j`, zero phase at center).
    fn set_band_pass_unity(&mut self, center_hz: f64, q: f64) {
        let f = center_hz.clamp(100.0, SAMPLE_RATE_F64 * 0.45);
        let w0 = 2.0 * PI * f / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.clamp(0.4, 8.0));

        let b0 = alpha;
        let b1 = 0.0;
        let b2 = -alpha;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    #[inline]
    fn process_sample(&mut self, input: [f32; 2]) -> [f32; 2] {
        let mut out = [0.0_f32; 2];
        for ch in 0..2 {
            let x = input[ch];
            let y = self.b0 * x + self.z1[ch];
            self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
            self.z2[ch] = self.b2 * x - self.a2 * y;
            out[ch] = y;
        }
        out
    }

    fn process_block_in_place(&mut self, frames: &mut [[f32; 2]]) {
        for slot in frames.iter_mut() {
            *slot = self.process_sample(*slot);
        }
        self.flush_denormals();
    }
}

/// Configurable smooth noise gate & expander with 4 dB hysteresis.
struct SmoothNoiseGate {
    envelope: f32,
    gain: f32,
    hold_samples_left: u32,
    was_enabled: bool,
    cached_attack_ms: u16,
    cached_release_ms: u16,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for SmoothNoiseGate {
    fn default() -> Self {
        Self {
            envelope: 0.0,
            gain: 1.0,
            hold_samples_left: 0,
            was_enabled: false,
            cached_attack_ms: 4,
            cached_release_ms: 160,
            attack_coeff: ms_to_one_pole_coeff(4.0),
            release_coeff: ms_to_one_pole_coeff(160.0),
        }
    }
}

impl SmoothNoiseGate {
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) {
        if !cfg.gate_enabled {
            self.was_enabled = false;
            return;
        }
        if !self.was_enabled {
            self.envelope = 0.0;
            self.gain = db_to_linear(f32::from(cfg.gate_floor_db));
            self.hold_samples_left = 0;
            self.was_enabled = true;
        }
        if self.cached_attack_ms != cfg.gate_attack_ms {
            self.cached_attack_ms = cfg.gate_attack_ms;
            self.attack_coeff = ms_to_one_pole_coeff(f32::from(cfg.gate_attack_ms));
        }
        if self.cached_release_ms != cfg.gate_release_ms {
            self.cached_release_ms = cfg.gate_release_ms;
            self.release_coeff = ms_to_one_pole_coeff(f32::from(cfg.gate_release_ms));
        }

        let open_thresh = db_to_linear(f32::from(cfg.gate_threshold_db));
        let close_thresh = db_to_linear(f32::from(cfg.gate_threshold_db) - 4.0);
        let floor_gain = db_to_linear(f32::from(cfg.gate_floor_db)).clamp(0.001, 1.0);
        let hold_samples = (u32::from(cfg.gate_hold_ms) * AUDIO_SAMPLE_RATE) / 1000;
        let env_atk = ms_to_one_pole_coeff(2.0);
        let env_rel = ms_to_one_pole_coeff(25.0);

        for slot in frames.iter_mut() {
            let level = slot[0].abs().max(slot[1].abs());
            let ec = if level > self.envelope {
                env_atk
            } else {
                env_rel
            };
            self.envelope += (level - self.envelope) * ec;

            let target_gain = if self.envelope >= open_thresh {
                self.hold_samples_left = hold_samples;
                1.0
            } else if self.hold_samples_left > 0 {
                if self.envelope >= close_thresh {
                    self.hold_samples_left = hold_samples;
                } else {
                    self.hold_samples_left -= 1;
                }
                1.0
            } else {
                floor_gain
            };

            let gc = if target_gain > self.gain {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            self.gain += (target_gain - self.gain) * gc;
            slot[0] *= self.gain;
            slot[1] *= self.gain;
        }
        self.envelope = flush_denormal(self.envelope);
    }
}

/// 5-Band Parametric Biquad EQ (Low Shelf, 3× Peaking, High Shelf) with per-band bypass.
#[derive(Default)]
struct ParametricEq5 {
    filters: [StereoBiquad; 5],
    cached: [Option<EqBandConfig>; 5],
    was_enabled: bool,
}

impl ParametricEq5 {
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) {
        if !cfg.eq_enabled {
            self.was_enabled = false;
            return;
        }
        if !self.was_enabled {
            for f in &mut self.filters {
                f.reset();
            }
            self.was_enabled = true;
        }

        for idx in 0..5 {
            let band = cfg.eq_bands[idx];
            if band.gain_db_tenths == 0 {
                // Skip completely for 0 dB bands (zero CPU, bit-exact passthrough).
                if self.cached[idx].is_some_and(|prev| prev.gain_db_tenths != 0) {
                    self.filters[idx].reset();
                }
                self.cached[idx] = Some(band);
                continue;
            }
            if self.cached[idx] != Some(band) {
                let freq = f64::from(band.freq_hz);
                let gain = f64::from(band.gain_db_tenths) / 10.0;
                let q = f64::from(band.q_hundredths.max(30)) / 100.0;
                match idx {
                    0 => self.filters[idx].set_low_shelf(freq, gain, q),
                    4 => self.filters[idx].set_high_shelf(freq, gain, q),
                    _ => self.filters[idx].set_peaking(freq, gain, q),
                }
                self.cached[idx] = Some(band);
            }
            self.filters[idx].process_block_in_place(frames);
        }
    }
}

/// Split-band dynamic De-Esser using a unity-gain zero-phase bandpass sibilance isolator.
struct SplitBandDeEsser {
    bandpass: StereoBiquad,
    cached_freq_hz: u16,
    envelope: f32,
    gain: f32,
    was_enabled: bool,
}

impl Default for SplitBandDeEsser {
    fn default() -> Self {
        let mut bandpass = StereoBiquad::identity();
        bandpass.set_band_pass_unity(6500.0, 2.0);
        Self {
            bandpass,
            cached_freq_hz: 6500,
            envelope: 0.0,
            gain: 1.0,
            was_enabled: false,
        }
    }
}

impl SplitBandDeEsser {
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) {
        if !cfg.deesser_enabled || cfg.deesser_max_reduction_db == 0 {
            self.was_enabled = false;
            return;
        }
        if !self.was_enabled {
            self.bandpass.reset();
            self.envelope = 0.0;
            self.gain = 1.0;
            self.was_enabled = true;
        }
        if self.cached_freq_hz != cfg.deesser_freq_hz {
            self.cached_freq_hz = cfg.deesser_freq_hz;
            self.bandpass
                .set_band_pass_unity(f64::from(cfg.deesser_freq_hz), 2.0);
        }

        let thresh_db = f32::from(cfg.deesser_threshold_db);
        let max_red_db = f32::from(cfg.deesser_max_reduction_db);
        let env_atk = ms_to_one_pole_coeff(1.5);
        let env_rel = ms_to_one_pole_coeff(40.0);
        let gain_atk = ms_to_one_pole_coeff(1.5);
        let gain_rel = ms_to_one_pole_coeff(45.0);

        for slot in frames.iter_mut() {
            let x = *slot;
            let sib = self.bandpass.process_sample(x);
            let sib_level = sib[0].abs().max(sib[1].abs());
            let ec = if sib_level > self.envelope {
                env_atk
            } else {
                env_rel
            };
            self.envelope += (sib_level - self.envelope) * ec;

            let sib_db = linear_to_db(self.envelope);
            let target_gain = if sib_db > thresh_db {
                // Smooth 4:1 attenuation of sibilance capped at `max_red_db`.
                let red_db = ((sib_db - thresh_db) * 0.75).min(max_red_db);
                db_to_linear(-red_db)
            } else {
                1.0
            };

            let gc = if target_gain < self.gain {
                gain_atk
            } else {
                gain_rel
            };
            self.gain += (target_gain - self.gain) * gc;

            // Because `bandpass` has H(f0) = 1.0 + 0j and H(DC) = 0, subtracting `(1 - gain) * sib`
            // attenuates the sibilant band cleanly while leaving low/mid vocal body untouched.
            let cut = 1.0 - self.gain;
            slot[0] = x[0] - cut * sib[0];
            slot[1] = x[1] - cut * sib[1];
        }
        self.bandpass.flush_denormals();
        self.envelope = flush_denormal(self.envelope);
    }
}

/// Broadcast soft-knee vocal compressor with live gain-reduction metering.
struct BroadcastCompressor {
    gain_red_db: f32,
    was_enabled: bool,
    cached_attack_ms: u16,
    cached_release_ms: u16,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for BroadcastCompressor {
    fn default() -> Self {
        Self {
            gain_red_db: 0.0,
            was_enabled: false,
            cached_attack_ms: 8,
            cached_release_ms: 140,
            attack_coeff: ms_to_one_pole_coeff(8.0),
            release_coeff: ms_to_one_pole_coeff(140.0),
        }
    }
}

impl BroadcastCompressor {
    /// Process in-place and return peak gain reduction in dB (`<= 0.0`).
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) -> f32 {
        if !cfg.compressor_enabled {
            self.was_enabled = false;
            self.gain_red_db = 0.0;
            return 0.0;
        }
        if !self.was_enabled {
            self.gain_red_db = 0.0;
            self.was_enabled = true;
        }
        if self.cached_attack_ms != cfg.comp_attack_ms {
            self.cached_attack_ms = cfg.comp_attack_ms;
            self.attack_coeff = ms_to_one_pole_coeff(f32::from(cfg.comp_attack_ms));
        }
        if self.cached_release_ms != cfg.comp_release_ms {
            self.cached_release_ms = cfg.comp_release_ms;
            self.release_coeff = ms_to_one_pole_coeff(f32::from(cfg.comp_release_ms));
        }

        const KNEE_DB: f32 = 6.0;
        const HALF_KNEE: f32 = KNEE_DB * 0.5;
        let thresh_db = f32::from(cfg.comp_threshold_db);
        let ratio = (f32::from(cfg.comp_ratio_tenths.max(10)) / 10.0).max(1.0);
        let slope = (1.0 / ratio) - 1.0; // <= 0.0
        let makeup_lin = db_to_linear(f32::from(cfg.comp_makeup_db_tenths) / 10.0);
        let mut min_gr_db = 0.0_f32;

        for slot in frames.iter_mut() {
            let level = slot[0].abs().max(slot[1].abs());
            let in_db = linear_to_db(level);
            let over = in_db - thresh_db;
            let target_gr_db = if over <= -HALF_KNEE {
                0.0
            } else if over < HALF_KNEE {
                let d = over + HALF_KNEE;
                (slope * d * d) / (2.0 * KNEE_DB)
            } else {
                slope * over
            };

            // More negative target_gr_db = deeper compression (attack); returning toward 0 = release.
            let coeff = if target_gr_db < self.gain_red_db {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            self.gain_red_db += (target_gr_db - self.gain_red_db) * coeff;
            min_gr_db = min_gr_db.min(self.gain_red_db);

            let g = db_to_linear(self.gain_red_db) * makeup_lin;
            slot[0] *= g;
            slot[1] *= g;
        }
        self.gain_red_db = flush_denormal(self.gain_red_db);
        min_gr_db
    }
}

/// "Clipguard-style" 2 ms lookahead soft-knee brickwall anti-clip limiter.
///
/// Guarantees output strictly respects `ceiling_db` even on sudden +18 dB vocal screams or laughs
/// without harsh digital clipping distortion.
struct ClipguardLimiter {
    delay: [[f32; 2]; LIMITER_LOOKAHEAD_FRAMES],
    peaks: [f32; LIMITER_LOOKAHEAD_FRAMES],
    write_pos: usize,
    window_max: f32,
    gain: f32,
    was_enabled: bool,
}

impl Default for ClipguardLimiter {
    fn default() -> Self {
        Self {
            delay: [[0.0; 2]; LIMITER_LOOKAHEAD_FRAMES],
            peaks: [0.0; LIMITER_LOOKAHEAD_FRAMES],
            write_pos: 0,
            window_max: 0.0,
            gain: 1.0,
            was_enabled: false,
        }
    }
}

impl ClipguardLimiter {
    /// Process in-place and return peak limiter gain reduction in dB (`<= 0.0`).
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) -> f32 {
        if !cfg.limiter_enabled {
            self.was_enabled = false;
            return 0.0;
        }
        if !self.was_enabled {
            self.delay = [[0.0; 2]; LIMITER_LOOKAHEAD_FRAMES];
            self.peaks = [0.0; LIMITER_LOOKAHEAD_FRAMES];
            self.write_pos = 0;
            self.window_max = 0.0;
            self.gain = 1.0;
            self.was_enabled = true;
        }

        let ceiling =
            db_to_linear(f32::from(cfg.limiter_ceiling_db_tenths) / 10.0).clamp(0.1, 0.99);
        // Reach full attenuation within the 2 ms lookahead window; release smoothly over 65 ms.
        let atk_coeff = ms_to_one_pole_coeff(0.5);
        let rel_coeff = ms_to_one_pole_coeff(65.0);
        let mut min_gain = 1.0_f32;

        for slot in frames.iter_mut() {
            let incoming = *slot;
            let in_peak = incoming[0].abs().max(incoming[1].abs());
            let delayed = self.delay[self.write_pos];
            let evicted_peak = self.peaks[self.write_pos];

            self.delay[self.write_pos] = incoming;
            self.peaks[self.write_pos] = in_peak;
            self.write_pos = (self.write_pos + 1) % LIMITER_LOOKAHEAD_FRAMES;

            if in_peak >= self.window_max {
                self.window_max = in_peak;
            } else if evicted_peak >= self.window_max - 1e-7 {
                let mut m = 0.0_f32;
                for &p in &self.peaks {
                    if p > m {
                        m = p;
                    }
                }
                self.window_max = m;
            }

            let target_gain = if self.window_max > ceiling {
                ceiling / self.window_max
            } else {
                1.0
            };
            let coeff = if target_gain < self.gain {
                atk_coeff
            } else {
                rel_coeff
            };
            self.gain += (target_gain - self.gain) * coeff;

            // Brickwall safety guarantee on the delayed output sample.
            let delayed_peak = delayed[0].abs().max(delayed[1].abs());
            let effective_gain = if delayed_peak * self.gain > ceiling {
                let brick = ceiling / delayed_peak;
                self.gain = self.gain.min(brick);
                brick
            } else {
                self.gain
            };
            min_gain = min_gain.min(effective_gain);

            slot[0] = (delayed[0] * effective_gain).clamp(-ceiling, ceiling);
            slot[1] = (delayed[1] * effective_gain).clamp(-ceiling, ceiling);
        }

        if min_gain >= 0.999 {
            0.0
        } else {
            linear_to_db(min_gain).min(0.0)
        }
    }
}

struct ActiveMicDspState {
    hpf: StereoBiquad,
    hpf_cached_hz: u16,
    hpf_was_enabled: bool,
    gate: SmoothNoiseGate,
    eq: ParametricEq5,
    deesser: SplitBandDeEsser,
    compressor: BroadcastCompressor,
    limiter: ClipguardLimiter,
}

impl Default for ActiveMicDspState {
    fn default() -> Self {
        let mut hpf = StereoBiquad::identity();
        hpf.set_high_pass(85.0);
        Self {
            hpf,
            hpf_cached_hz: 85,
            hpf_was_enabled: false,
            gate: SmoothNoiseGate::default(),
            eq: ParametricEq5::default(),
            deesser: SplitBandDeEsser::default(),
            compressor: BroadcastCompressor::default(),
            limiter: ClipguardLimiter::default(),
        }
    }
}

/// Lazily-allocated 6-stage pure-Rust microphone DSP effects rack (`P3-04`).
///
/// Consumes **zero bytes** and **0% CPU** while `MicDspConfig::enabled == false`.
#[derive(Default)]
pub struct MicDspRack {
    state: Option<Box<ActiveMicDspState>>,
}

impl MicDspRack {
    /// Process one 10 ms (`480`-frame @ 48 kHz) stereo microphone buffer in-place.
    pub fn process_10ms_48k(
        &mut self,
        cfg: &MicDspConfig,
        frames: &mut [[f32; 2]],
    ) -> DspTelemetry {
        if !cfg.enabled {
            // Drop DSP state immediately when master bypass is engaged -> 0 bytes allocated.
            self.state = None;
            return DspTelemetry::default();
        }
        if frames.is_empty() || !cfg.any_stage_active() {
            return DspTelemetry::default();
        }

        let st = self
            .state
            .get_or_insert_with(|| Box::new(ActiveMicDspState::default()));

        // Stage 1: 2nd-order Butterworth High-Pass Filter (desk/fan rumble removal).
        if cfg.hpf_enabled {
            if !st.hpf_was_enabled {
                st.hpf.reset();
                st.hpf_was_enabled = true;
            }
            if st.hpf_cached_hz != cfg.hpf_cutoff_hz {
                st.hpf_cached_hz = cfg.hpf_cutoff_hz;
                st.hpf.set_high_pass(f64::from(cfg.hpf_cutoff_hz));
            }
            st.hpf.process_block_in_place(frames);
        } else {
            st.hpf_was_enabled = false;
        }

        // Stage 2: Smooth Noise Gate & Expander.
        st.gate.process(cfg, frames);

        // Stage 3: 5-Band Parametric Biquad EQ.
        st.eq.process(cfg, frames);

        // Stage 4: Split-Band Dynamic De-Esser.
        st.deesser.process(cfg, frames);

        // Stage 5: Broadcast Soft-Knee Vocal Compressor.
        let comp_gr_db = st.compressor.process(cfg, frames);

        // Stage 6: Clipguard-Style 2 ms Lookahead Brickwall Limiter.
        let lim_gr_db = st.limiter.process(cfg, frames);

        DspTelemetry {
            gain_reduction_db: (comp_gr_db + lim_gr_db).min(0.0),
        }
    }
}

struct ActiveAutoDuckState {
    envelope: f32,
    gain: f32,
    hold_samples_left: u32,
    cached_attack_ms: u16,
    cached_release_ms: u16,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for ActiveAutoDuckState {
    fn default() -> Self {
        Self {
            envelope: 0.0,
            gain: 1.0,
            hold_samples_left: 0,
            cached_attack_ms: 25,
            cached_release_ms: 350,
            attack_coeff: ms_to_one_pole_coeff(25.0),
            release_coeff: ms_to_one_pole_coeff(350.0),
        }
    }
}

/// Lazily-allocated sidechain Auto-Ducker (`P3-04`): smoothly attenuates desktop/system audio
/// whenever the microphone is transmitting speech above `AutoDuckConfig::threshold_db`.
#[derive(Default)]
pub struct AutoDucker {
    state: Option<Box<ActiveAutoDuckState>>,
}

impl AutoDucker {
    /// Update the sidechain ducking envelope from one 10 ms microphone frame block.
    ///
    /// When `sys_frames` is `Some(...)`, applies per-sample smoothed attenuation directly to the
    /// system/desktop audio block. When `sys_frames` is `None` (e.g., `SevenTrackPerApp` where
    /// `DesktopAll` remains pristine and `MasterMix` ramps `prev_gain -> end_gain`), returns the
    /// exact target gain & attenuation dB without mutating `DesktopAll`.
    pub fn process_10ms_48k(
        &mut self,
        cfg: &AutoDuckConfig,
        mic_frames: &[[f32; 2]],
        mic_transmitting: bool,
        mut sys_frames: Option<&mut [[f32; 2]]>,
    ) -> DuckTelemetry {
        if !cfg.enabled {
            self.state = None;
            return DuckTelemetry::default();
        }
        if mic_frames.is_empty() {
            return DuckTelemetry::default();
        }

        let st = self
            .state
            .get_or_insert_with(|| Box::new(ActiveAutoDuckState::default()));

        if st.cached_attack_ms != cfg.attack_ms {
            st.cached_attack_ms = cfg.attack_ms;
            st.attack_coeff = ms_to_one_pole_coeff(f32::from(cfg.attack_ms));
        }
        if st.cached_release_ms != cfg.release_ms {
            st.cached_release_ms = cfg.release_ms;
            st.release_coeff = ms_to_one_pole_coeff(f32::from(cfg.release_ms));
        }

        let open_thresh = db_to_linear(f32::from(cfg.threshold_db));
        let close_thresh = db_to_linear(f32::from(cfg.threshold_db) - 3.0);
        let duck_target_gain = db_to_linear(-f32::from(cfg.duck_amount_db)).clamp(0.05, 1.0);
        let env_atk = ms_to_one_pole_coeff(3.0);
        let env_rel = ms_to_one_pole_coeff(30.0);
        let mut min_gain = 1.0_f32;

        for (i, &[ml, mr]) in mic_frames.iter().enumerate() {
            let level = if mic_transmitting {
                ml.abs().max(mr.abs())
            } else {
                0.0
            };
            let ec = if level > st.envelope {
                env_atk
            } else {
                env_rel
            };
            st.envelope += (level - st.envelope) * ec;

            let target_gain = if st.envelope >= open_thresh {
                st.hold_samples_left = DUCK_HOLD_SAMPLES;
                duck_target_gain
            } else if st.hold_samples_left > 0 {
                if st.envelope >= close_thresh {
                    st.hold_samples_left = DUCK_HOLD_SAMPLES;
                } else {
                    st.hold_samples_left -= 1;
                }
                duck_target_gain
            } else {
                1.0
            };

            let gc = if target_gain < st.gain {
                st.attack_coeff
            } else {
                st.release_coeff
            };
            st.gain += (target_gain - st.gain) * gc;
            min_gain = min_gain.min(st.gain);

            if let Some(sys) = sys_frames.as_deref_mut()
                && let Some(slot) = sys.get_mut(i)
            {
                slot[0] *= st.gain;
                slot[1] *= st.gain;
            }
        }
        st.envelope = flush_denormal(st.envelope);

        let atten_db = if min_gain >= 0.999 {
            0.0
        } else {
            linear_to_db(min_gain).min(0.0)
        };
        DuckTelemetry {
            end_gain: st.gain.clamp(0.0, 1.0),
            attenuation_db: atten_db,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::time::Instant;

    use replay_core::{EqBandConfig, MicDspPreset};

    use super::*;

    fn sine_block(freq_hz: f32, amp: f32, start_sample: usize, len: usize) -> Vec<[f32; 2]> {
        (0..len)
            .map(|i| {
                let t = ((start_sample + i) as f32) / SAMPLE_RATE_F32;
                let s = (TAU * freq_hz * t).sin() * amp;
                [s, s]
            })
            .collect()
    }

    fn rms_db(frames: &[[f32; 2]]) -> f32 {
        let sum_sq: f32 = frames
            .iter()
            .map(|f| 0.5 * (f[0] * f[0] + f[1] * f[1]))
            .sum();
        let rms = (sum_sq / (frames.len().max(1) as f32)).sqrt();
        linear_to_db(rms)
    }

    #[test]
    fn disabled_rack_is_bit_exact_bypass_with_zero_allocation() {
        let mut rack = MicDspRack::default();
        let cfg = MicDspConfig::default();
        assert!(!cfg.enabled);
        let original = sine_block(440.0, 0.25, 0, 480);
        let mut buf = original.clone();
        let tel = rack.process_10ms_48k(&cfg, &mut buf);
        assert_eq!(buf, original);
        assert_eq!(tel.gain_reduction_db, 0.0);
        assert!(rack.state.is_none());
    }

    #[test]
    fn hpf_attenuates_40hz_rumble_while_passing_1khz_voice() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.limiter_enabled = false;
        cfg.hpf_enabled = true;
        cfg.hpf_cutoff_hz = 120;

        // Measure 40 Hz rumble attenuation after settling (200 ms).
        let mut low_in_db = 0.0;
        let mut low_out_db = 0.0;
        for tick in 0..20 {
            let mut buf = sine_block(40.0, 0.25, tick * 480, 480);
            low_in_db = rms_db(&buf);
            rack.process_10ms_48k(&cfg, &mut buf);
            low_out_db = rms_db(&buf);
        }
        assert!(
            low_in_db - low_out_db > 15.0,
            "expected >15 dB attenuation at 40 Hz with 120 Hz 2nd-order HPF, got {:.2} dB",
            low_in_db - low_out_db
        );

        // Measure 1 kHz voice passthrough (< 0.2 dB attenuation).
        let mut rack_mid = MicDspRack::default();
        let mut mid_in_db = 0.0;
        let mut mid_out_db = 0.0;
        for tick in 0..15 {
            let mut buf = sine_block(1000.0, 0.25, tick * 480, 480);
            mid_in_db = rms_db(&buf);
            rack_mid.process_10ms_48k(&cfg, &mut buf);
            mid_out_db = rms_db(&buf);
        }
        assert!(
            (mid_in_db - mid_out_db).abs() < 0.25,
            "expected <0.25 dB change at 1 kHz, got {:.2} dB",
            mid_in_db - mid_out_db
        );
    }

    #[test]
    fn parametric_eq_boosts_and_cuts_target_band_accurately() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.hpf_enabled = false;
        cfg.limiter_enabled = false;
        cfg.eq_enabled = true;
        cfg.eq_bands[3] = EqBandConfig::new(3500, 60, 120); // +6.0 dB @ 3.5 kHz

        let mut in_db = 0.0;
        let mut out_db = 0.0;
        for tick in 0..15 {
            let mut buf = sine_block(3500.0, 0.1, tick * 480, 480);
            in_db = rms_db(&buf);
            rack.process_10ms_48k(&cfg, &mut buf);
            out_db = rms_db(&buf);
        }
        let delta = out_db - in_db;
        assert!(
            (delta - 6.0).abs() < 0.35,
            "expected +6.0 dB boost at 3.5 kHz, got {delta:+.2} dB"
        );
    }

    #[test]
    fn smooth_gate_attenuates_room_noise_and_opens_for_speech() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.hpf_enabled = false;
        cfg.limiter_enabled = false;
        cfg.gate_enabled = true;
        cfg.gate_threshold_db = -36;
        cfg.gate_floor_db = -24;
        cfg.gate_hold_ms = 40;
        cfg.gate_release_ms = 60;

        // Quiet -50 dBFS room tone should stay attenuated near -24 dB floor.
        let mut quiet_out_db = 0.0;
        let quiet_amp = db_to_linear(-50.0);
        for tick in 0..25 {
            let mut buf = sine_block(500.0, quiet_amp, tick * 480, 480);
            rack.process_10ms_48k(&cfg, &mut buf);
            quiet_out_db = rms_db(&buf);
        }
        assert!(
            quiet_out_db < -70.0,
            "expected gated quiet noise < -70 dBFS, got {quiet_out_db:.2} dBFS"
        );

        // Loud -16 dBFS speech should open gate cleanly.
        let mut voice_in_db = 0.0;
        let mut voice_out_db = 0.0;
        let voice_amp = db_to_linear(-16.0);
        for tick in 0..10 {
            let mut buf = sine_block(500.0, voice_amp, tick * 480, 480);
            voice_in_db = rms_db(&buf);
            rack.process_10ms_48k(&cfg, &mut buf);
            voice_out_db = rms_db(&buf);
        }
        assert!(
            (voice_in_db - voice_out_db).abs() < 0.5,
            "expected open gate passthrough, delta {:.2} dB",
            voice_in_db - voice_out_db
        );
    }

    #[test]
    fn split_band_deesser_tames_sibilance_without_dulling_voice_body() {
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.hpf_enabled = false;
        cfg.limiter_enabled = false;
        cfg.deesser_enabled = true;
        cfg.deesser_freq_hz = 6500;
        cfg.deesser_threshold_db = -26;
        cfg.deesser_max_reduction_db = 10;

        // High-level 6.5 kHz sibilance (-10 dBFS) should be reduced meaningfully.
        let mut rack_sib = MicDspRack::default();
        let mut sib_in_db = 0.0;
        let mut sib_out_db = 0.0;
        for tick in 0..15 {
            let mut buf = sine_block(6500.0, db_to_linear(-10.0), tick * 480, 480);
            sib_in_db = rms_db(&buf);
            rack_sib.process_10ms_48k(&cfg, &mut buf);
            sib_out_db = rms_db(&buf);
        }
        assert!(
            sib_in_db - sib_out_db > 6.0,
            "expected >6 dB sibilance reduction at 6.5 kHz, got {:.2} dB",
            sib_in_db - sib_out_db
        );

        // Strong 300 Hz vocal fundamental (-10 dBFS) should stay virtually untouched.
        let mut rack_body = MicDspRack::default();
        let mut body_in_db = 0.0;
        let mut body_out_db = 0.0;
        for tick in 0..15 {
            let mut buf = sine_block(300.0, db_to_linear(-10.0), tick * 480, 480);
            body_in_db = rms_db(&buf);
            rack_body.process_10ms_48k(&cfg, &mut buf);
            body_out_db = rms_db(&buf);
        }
        assert!(
            (body_in_db - body_out_db).abs() < 0.35,
            "expected 300 Hz voice body preserved (<0.35 dB delta), got {:.2} dB",
            body_in_db - body_out_db
        );
    }

    #[test]
    fn broadcast_compressor_reduces_loud_signal_and_reports_gr_meter() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.hpf_enabled = false;
        cfg.limiter_enabled = false;
        cfg.compressor_enabled = true;
        cfg.comp_threshold_db = -20;
        cfg.comp_ratio_tenths = 40; // 4:1
        cfg.comp_attack_ms = 5;
        cfg.comp_release_ms = 100;
        cfg.comp_makeup_db_tenths = 0;

        let mut last_gr = 0.0;
        let mut in_db = 0.0;
        let mut out_db = 0.0;
        // Peak at -8 dBFS (+12 dB above -20 dB threshold -> ~9 dB reduction at 4:1).
        for tick in 0..20 {
            let mut buf = sine_block(1000.0, db_to_linear(-8.0), tick * 480, 480);
            in_db = rms_db(&buf);
            let tel = rack.process_10ms_48k(&cfg, &mut buf);
            out_db = rms_db(&buf);
            last_gr = tel.gain_reduction_db;
        }
        assert!(
            last_gr < -5.0 && last_gr > -12.0,
            "expected compressor GR in [-12, -5] dB, got {last_gr:.2} dB"
        );
        assert!(
            in_db - out_db > 5.0,
            "expected >5 dB output level reduction, got {:.2} dB",
            in_db - out_db
        );
    }

    #[test]
    fn clipguard_lookahead_limiter_caps_sudden_scream_transient_strictly_below_ceiling() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.hpf_enabled = false;
        cfg.limiter_enabled = true;
        cfg.limiter_ceiling_db_tenths = -10; // -1.0 dBFS (~0.89125)
        let ceiling = db_to_linear(-1.0);

        // Start with quiet speech, then inject a sudden +12 dB (4.0 amplitude) scream transient!
        let mut max_out = 0.0_f32;
        let mut min_gr = 0.0_f32;
        for tick in 0..12 {
            let amp = if tick < 2 { 0.1 } else { 4.0 };
            let mut buf = sine_block(1200.0, amp, tick * 480, 480);
            let tel = rack.process_10ms_48k(&cfg, &mut buf);
            min_gr = min_gr.min(tel.gain_reduction_db);
            for &[l, r] in &buf {
                assert!(l.is_finite() && r.is_finite());
                max_out = max_out.max(l.abs()).max(r.abs());
            }
        }
        assert!(
            max_out <= ceiling + 1e-4,
            "Clipguard limiter breached ceiling {ceiling:.4}: peak {max_out:.4}"
        );
        assert!(
            min_gr < -10.0,
            "expected >10 dB limiter GR on +12 dB scream, got {min_gr:.2} dB"
        );
    }

    #[test]
    fn auto_ducker_ducks_system_audio_when_mic_speaks_and_recovers_on_silence() {
        let mut ducker = AutoDucker::default();
        let cfg = AutoDuckConfig {
            enabled: true,
            duck_amount_db: 12,
            threshold_db: -30,
            attack_ms: 15,
            release_ms: 100,
        };

        // Speak for 150 ms -> desktop should duck close to -12 dB.
        let mut ducked_db = 0.0;
        let mut tel = DuckTelemetry::default();
        for tick in 0..15 {
            let mic = sine_block(400.0, db_to_linear(-14.0), tick * 480, 480);
            let mut sys = sine_block(1000.0, 0.5, tick * 480, 480);
            let sys_in_db = rms_db(&sys);
            tel = ducker.process_10ms_48k(&cfg, &mic, true, Some(&mut sys));
            ducked_db = rms_db(&sys) - sys_in_db;
        }
        assert!(
            ducked_db < -10.5 && ducked_db > -12.5,
            "expected ~-12 dB ducking while speaking, got {ducked_db:.2} dB"
        );
        assert!(tel.attenuation_db < -10.5);

        // Stop speaking for 700 ms (hold 120 ms + release 100 ms * ~5 tau) -> desktop recovers near 0 dB.
        let silence = vec![[0.0_f32; 2]; 480];
        let mut recovered_delta = -12.0;
        for tick in 0..70 {
            let mut sys = sine_block(1000.0, 0.5, tick * 480, 480);
            let sys_in_db = rms_db(&sys);
            tel = ducker.process_10ms_48k(&cfg, &silence, true, Some(&mut sys));
            recovered_delta = rms_db(&sys) - sys_in_db;
        }
        assert!(
            recovered_delta.abs() < 0.5,
            "expected desktop audio recovery near 0 dB, got {recovered_delta:+.2} dB"
        );
        assert!(tel.end_gain > 0.96);

        // Disabling releases internal state immediately.
        let off = AutoDuckConfig::default();
        let _ = ducker.process_10ms_48k(&off, &silence, false, None);
        assert!(ducker.state.is_none());
    }

    #[test]
    fn full_six_stage_dsp_chain_stays_well_within_realtime_cpu_budget() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Broadcast);
        cfg.gate_enabled = true;
        let mut ducker = AutoDucker::default();
        let duck_cfg = AutoDuckConfig {
            enabled: true,
            ..AutoDuckConfig::default()
        };

        let mut mic_buf = sine_block(440.0, 0.25, 0, 480);
        let mut sys_buf = sine_block(880.0, 0.35, 0, 480);

        let start = Instant::now();
        // Process 1.0 full second of 48 kHz stereo audio (100 × 10 ms ticks).
        for _ in 0..100 {
            let _ = rack.process_10ms_48k(&cfg, &mut mic_buf);
            let _ = ducker.process_10ms_48k(&duck_cfg, &mic_buf, true, Some(&mut sys_buf));
        }
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        // Even in unoptimized debug builds, 100 × 10 ms ticks should finish far faster than real-time
        // (< 150 ms in debug; < 2 ms = < 0.2% CPU in release).
        assert!(
            elapsed_ms < 250.0,
            "expected 1 s of full 6-stage DSP + auto-ducking << 250 ms even in debug, took {elapsed_ms:.2} ms"
        );
        assert!(mic_buf.iter().all(|f| f[0].is_finite() && f[1].is_finite()));
        assert!(sys_buf.iter().all(|f| f[0].is_finite() && f[1].is_finite()));
    }
}
