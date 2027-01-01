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
/// Power-of-two capacity (`> LIMITER_LOOKAHEAD_FRAMES`) for the O(1) monotonic peak deque.
const LIMITER_DEQUE_CAP: usize = 128;
const LIMITER_DEQUE_MASK: usize = LIMITER_DEQUE_CAP - 1;
const _: () =
    assert!(LIMITER_DEQUE_CAP.is_power_of_two() && LIMITER_DEQUE_CAP > LIMITER_LOOKAHEAD_FRAMES);
/// Flush biquad state every 16 frames (~0.33 ms) so fast-decaying high-frequency poles
/// (10 kHz high-shelf, 6.5 kHz bandpass) never drift into subnormals during silence tails.
const BIQUAD_FLUSH_CHUNK: usize = 16;
/// Minimum speech hold before releasing sidechain auto-ducking (prevents syllable pumping).
const DUCK_HOLD_SAMPLES: u32 = (AUDIO_SAMPLE_RATE * 120) / 1000; // 120 ms

/// `20.0 / log2(10.0)` — converts `log2(linear)` to dB.
const LOG2_TO_DB: f32 = 6.020_6;
/// `log2(10.0) / 20.0` — converts dB to `log2(linear)`.
const DB_TO_LOG2: f32 = 0.166_096_4;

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

/// Branchless hardware `maxss` when `b` is finite (`if a > b { a } else { b }` returns `b` on `NaN`).
#[inline]
fn fast_max(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}

/// Branchless hardware `minss` when `b` is finite (`if a < b { a } else { b }` returns `b` on `NaN`).
#[inline]
fn fast_min(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// Branchless `maxss` + `minss` clamp (`lo <= hi`, both finite; maps `NaN` -> `lo`).
#[inline]
fn fast_clamp(x: f32, lo: f32, hi: f32) -> f32 {
    fast_min(fast_max(x, lo), hi)
}

/// Branchless IEEE-754 bit-manipulation + degree-4 minimax `log2(x)`.
///
/// Max error across `-120 dBFS .. +24 dBFS` is `< 6.5e-4 dB` (`< 1.1e-4` in `log2`), with zero
/// CRT calls, zero `unsafe`, exact integer powers of two (`fast_log2_f32(1.0) == 0.0`), and
/// guaranteed finite output for `0.0`, negatives, subnormals, `NaN`, and `±Inf`.
#[inline]
fn fast_log2_f32(x: f32) -> f32 {
    // Maps `NaN`/`<= 0`/subnormal -> `f32::MIN_POSITIVE` (`2^-126`) and `+Inf` -> `f32::MAX`.
    let xc = fast_clamp(x, f32::MIN_POSITIVE, f32::MAX);
    let bits = xc.to_bits();
    // Center reduced mantissa `m` in `[sqrt(0.5), sqrt(2))` around `1.0` (`0x3f35_04f3` ≈ sqrt(0.5)).
    let e = (bits.wrapping_sub(0x3f35_04f3) as i32) >> 23;
    let m = f32::from_bits(bits.wrapping_sub((e as u32).wrapping_shl(23)));
    let t = m - 1.0;
    let t2 = t * t;
    // Degree-4 minimax polynomial for `log2(1 + t)` on `[sqrt(0.5) - 1, sqrt(2) - 1]` with p(0) = 0.
    const C1: f32 = 1.441_762_8;
    const C2: f32 = -0.724_901_5;
    const C3: f32 = 0.517_469;
    const C4: f32 = -0.329_604_98;
    let p = (C1 + C2 * t) + t2 * (C3 + C4 * t);
    (e as f32) + t * p
}

/// Branchless IEEE-754 bit-manipulation + degree-4 minimax `2^x`.
///
/// Max relative error across `-120 dBFS .. +24 dBFS` is `< 4e-6` (`< 4e-5 dB`), with zero CRT
/// calls, zero `unsafe`, exact integer powers of two (`fast_exp2_f32(0.0) == 1.0`), and strictly
/// positive finite normal output (zero subnormals, zero `NaN`/`Inf`).
#[inline]
fn fast_exp2_f32(x: f32) -> f32 {
    // `1.5 * 2^23` (`0x4b40_0000`) has ULP == 1.0, so adding it rounds `xc` to nearest integer in
    // hardware (`addss`) and places `k + 0x4b40_0000` directly in the bit pattern — zero `f32 as i32`
    // saturating casts and zero CRT `roundf`/`floorf` calls.
    const MAGIC_ROUND: f32 = 12_582_912.0;
    const EXP_BIAS_OFFSET: u32 = 0x4b3f_ff81; // 0x4b40_0000 - 127
    let xc = fast_clamp(x, -126.0, 127.0);
    let shifted = xc + MAGIC_ROUND;
    let kf = shifted - MAGIC_ROUND;
    let f = xc - kf;
    let f2 = f * f;
    let pow2k = f32::from_bits(shifted.to_bits().wrapping_sub(EXP_BIAS_OFFSET) << 23);
    // Degree-4 minimax polynomial for `2^f` on `[-0.5, 0.5]` with p(0) = 1.0.
    const C1: f32 = 0.693_121_55;
    const C2: f32 = 0.240_220_31;
    const C3: f32 = 0.055_919_502;
    const C4: f32 = 0.009_681_436;
    let poly = 1.0 + f * ((C1 + C2 * f) + f2 * (C3 + C4 * f));
    pow2k * poly
}

#[inline]
fn ms_to_one_pole_coeff(ms: f32) -> f32 {
    let samples = (ms.max(0.1) * 0.001) * SAMPLE_RATE_F32;
    (1.0 - (-1.0 / samples).exp()).clamp(1e-5, 1.0)
}

/// Flushes tiny (`< 2^-66 ≈ 1.35e-20`, `-397 dBFS`), subnormal, and non-finite (`NaN`/`Inf`)
/// state values to `0.0` using pure integer bit checks (zero FPU subnormal assists).
#[inline]
fn flush_denormal(v: f32) -> f32 {
    const LOW_BITS: u32 = 0x1e80_0000; // 2^-66 ≈ 1.355e-20
    const INF_BITS: u32 = 0x7f80_0000;
    let mag = v.to_bits() & 0x7fff_ffff;
    if mag.wrapping_sub(LOW_BITS) >= (INF_BITS - LOW_BITS) {
        0.0
    } else {
        v
    }
}

/// Pure integer bit-pattern test for subnormal, `Inf`, or `NaN` values (zero FPU instructions).
#[inline]
const fn is_subnormal_or_non_finite(x: f32) -> bool {
    let mag = x.to_bits() & 0x7fff_ffff;
    (mag >= 0x7f80_0000) | (mag.wrapping_sub(1) < 0x007f_ffff)
}

#[inline]
fn has_subnormal_or_non_finite(frames: &[[f32; 2]]) -> bool {
    let mut bad = false;
    for &[l, r] in frames {
        bad |= is_subnormal_or_non_finite(l) | is_subnormal_or_non_finite(r);
    }
    bad
}

/// Scrubs any `NaN`, `Inf`, or subnormal input samples to `0.0` in pure integer ops.
///
/// Normal finite audio takes only the read-only integer scan with zero float ops and zero writes.
#[inline]
fn sanitize_block_in_place(frames: &mut [[f32; 2]]) {
    if has_subnormal_or_non_finite(frames) {
        sanitize_block_slow(frames);
    }
}

#[cold]
#[inline(never)]
fn sanitize_block_slow(frames: &mut [[f32; 2]]) {
    for slot in frames.iter_mut() {
        if is_subnormal_or_non_finite(slot[0]) {
            slot[0] = 0.0;
        }
        if is_subnormal_or_non_finite(slot[1]) {
            slot[1] = 0.0;
        }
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

    fn process_block_in_place(&mut self, frames: &mut [[f32; 2]]) {
        let b0 = self.b0;
        let b1 = self.b1;
        let b2 = self.b2;
        let a1 = self.a1;
        let a2 = self.a2;
        let mut z1_l = self.z1[0];
        let mut z2_l = self.z2[0];
        let mut z1_r = self.z1[1];
        let mut z2_r = self.z2[1];

        for chunk in frames.chunks_mut(BIQUAD_FLUSH_CHUNK) {
            for slot in chunk.iter_mut() {
                let xl = slot[0];
                let xr = slot[1];
                let yl = b0 * xl + z1_l;
                let yr = b0 * xr + z1_r;
                // Reassociated `(b1 * x + z2) - a1 * y` computes `b1 * x + z2` in parallel with
                // `y = b0 * x + z1`, shortening the critical recurrence chain from 4 FP ops to 3.
                z1_l = (b1 * xl + z2_l) - a1 * yl;
                z2_l = b2 * xl - a2 * yl;
                z1_r = (b1 * xr + z2_r) - a1 * yr;
                z2_r = b2 * xr - a2 * yr;
                slot[0] = yl;
                slot[1] = yr;
            }
            z1_l = flush_denormal(z1_l);
            z2_l = flush_denormal(z2_l);
            z1_r = flush_denormal(z1_r);
            z2_r = flush_denormal(z2_r);
        }

        self.z1 = [z1_l, z1_r];
        self.z2 = [z2_l, z2_r];
    }

    /// Process `N` cascaded stereo biquads in a single fused loop so the CPU pipelines adjacent
    /// stages in parallel rather than stalling serially on each filter's IIR recurrence latency.
    fn process_cascade_in_place<const N: usize>(
        filters: &mut [StereoBiquad; 5],
        indices: [usize; N],
        frames: &mut [[f32; 2]],
    ) {
        let mut b0 = [0.0_f32; N];
        let mut b1 = [0.0_f32; N];
        let mut b2 = [0.0_f32; N];
        let mut a1 = [0.0_f32; N];
        let mut a2 = [0.0_f32; N];
        let mut z1_l = [0.0_f32; N];
        let mut z2_l = [0.0_f32; N];
        let mut z1_r = [0.0_f32; N];
        let mut z2_r = [0.0_f32; N];

        for k in 0..N {
            let f = &filters[indices[k]];
            b0[k] = f.b0;
            b1[k] = f.b1;
            b2[k] = f.b2;
            a1[k] = f.a1;
            a2[k] = f.a2;
            z1_l[k] = f.z1[0];
            z2_l[k] = f.z2[0];
            z1_r[k] = f.z1[1];
            z2_r[k] = f.z2[1];
        }

        for chunk in frames.chunks_mut(BIQUAD_FLUSH_CHUNK) {
            for slot in chunk.iter_mut() {
                let mut xl = slot[0];
                let mut xr = slot[1];
                for k in 0..N {
                    let yl = b0[k] * xl + z1_l[k];
                    let yr = b0[k] * xr + z1_r[k];
                    z1_l[k] = (b1[k] * xl + z2_l[k]) - a1[k] * yl;
                    z2_l[k] = b2[k] * xl - a2[k] * yl;
                    z1_r[k] = (b1[k] * xr + z2_r[k]) - a1[k] * yr;
                    z2_r[k] = b2[k] * xr - a2[k] * yr;
                    xl = yl;
                    xr = yr;
                }
                slot[0] = xl;
                slot[1] = xr;
            }
            for k in 0..N {
                z1_l[k] = flush_denormal(z1_l[k]);
                z2_l[k] = flush_denormal(z2_l[k]);
                z1_r[k] = flush_denormal(z1_r[k]);
                z2_r[k] = flush_denormal(z2_r[k]);
            }
        }

        for k in 0..N {
            let f = &mut filters[indices[k]];
            f.z1 = [z1_l[k], z1_r[k]];
            f.z2 = [z2_l[k], z2_r[k]];
        }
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
    cached_threshold_db: i8,
    cached_floor_db: i8,
    attack_coeff: f32,
    release_coeff: f32,
    open_thresh: f32,
    close_thresh: f32,
    floor_gain: f32,
    env_atk: f32,
    env_rel: f32,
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
            cached_threshold_db: -42,
            cached_floor_db: -28,
            attack_coeff: ms_to_one_pole_coeff(4.0),
            release_coeff: ms_to_one_pole_coeff(160.0),
            open_thresh: db_to_linear(-42.0),
            close_thresh: db_to_linear(-46.0),
            floor_gain: db_to_linear(-28.0).clamp(0.001, 1.0),
            env_atk: ms_to_one_pole_coeff(2.0),
            env_rel: ms_to_one_pole_coeff(25.0),
        }
    }
}

impl SmoothNoiseGate {
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) {
        if !cfg.gate_enabled {
            self.was_enabled = false;
            return;
        }
        if self.cached_attack_ms != cfg.gate_attack_ms {
            self.cached_attack_ms = cfg.gate_attack_ms;
            self.attack_coeff = ms_to_one_pole_coeff(f32::from(cfg.gate_attack_ms));
        }
        if self.cached_release_ms != cfg.gate_release_ms {
            self.cached_release_ms = cfg.gate_release_ms;
            self.release_coeff = ms_to_one_pole_coeff(f32::from(cfg.gate_release_ms));
        }
        if self.cached_threshold_db != cfg.gate_threshold_db {
            self.cached_threshold_db = cfg.gate_threshold_db;
            let thresh_db = f32::from(cfg.gate_threshold_db);
            self.open_thresh = db_to_linear(thresh_db);
            self.close_thresh = db_to_linear(thresh_db - 4.0);
        }
        if self.cached_floor_db != cfg.gate_floor_db {
            self.cached_floor_db = cfg.gate_floor_db;
            self.floor_gain = db_to_linear(f32::from(cfg.gate_floor_db)).clamp(0.001, 1.0);
        }
        if !self.was_enabled {
            self.envelope = 0.0;
            self.gain = self.floor_gain;
            self.hold_samples_left = 0;
            self.was_enabled = true;
        }

        let open_thresh = self.open_thresh;
        let close_thresh = self.close_thresh;
        let floor_gain = self.floor_gain;
        let hold_samples = (u32::from(cfg.gate_hold_ms) * AUDIO_SAMPLE_RATE) / 1000;
        let env_atk = self.env_atk;
        let env_rel = self.env_rel;
        let attack_coeff = self.attack_coeff;
        let release_coeff = self.release_coeff;

        let mut envelope = self.envelope;
        let mut gain = self.gain;
        let mut hold_samples_left = self.hold_samples_left;

        for slot in frames.iter_mut() {
            let level = fast_max(slot[0].abs(), slot[1].abs());
            let ec = if level > envelope { env_atk } else { env_rel };
            envelope += (level - envelope) * ec;

            let target_gain = if envelope >= open_thresh {
                hold_samples_left = hold_samples;
                1.0
            } else if hold_samples_left > 0 {
                if envelope >= close_thresh {
                    hold_samples_left = hold_samples;
                } else {
                    hold_samples_left -= 1;
                }
                1.0
            } else {
                floor_gain
            };

            let gc = if target_gain > gain {
                attack_coeff
            } else {
                release_coeff
            };
            gain += (target_gain - gain) * gc;
            slot[0] *= gain;
            slot[1] *= gain;
        }
        self.envelope = flush_denormal(envelope);
        self.gain = fast_clamp(gain, 0.001, 1.0);
        self.hold_samples_left = hold_samples_left;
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

        let mut active = [0_usize; 5];
        let mut active_len = 0_usize;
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
            active[active_len] = idx;
            active_len += 1;
        }

        match active_len {
            0 => {}
            1 => self.filters[active[0]].process_block_in_place(frames),
            2 => StereoBiquad::process_cascade_in_place(
                &mut self.filters,
                [active[0], active[1]],
                frames,
            ),
            3 => StereoBiquad::process_cascade_in_place(
                &mut self.filters,
                [active[0], active[1], active[2]],
                frames,
            ),
            4 => StereoBiquad::process_cascade_in_place(
                &mut self.filters,
                [active[0], active[1], active[2], active[3]],
                frames,
            ),
            _ => StereoBiquad::process_cascade_in_place(
                &mut self.filters,
                [active[0], active[1], active[2], active[3], active[4]],
                frames,
            ),
        }
    }
}

/// Split-band dynamic De-Esser using a unity-gain zero-phase bandpass sibilance isolator.
struct SplitBandDeEsser {
    bandpass: StereoBiquad,
    cached_freq_hz: u16,
    cached_threshold_db: i8,
    cached_max_reduction_db: u8,
    thresh_lin: f32,
    min_gain_lin: f32,
    env_atk: f32,
    env_rel: f32,
    gain_atk: f32,
    gain_rel: f32,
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
            cached_threshold_db: -24,
            cached_max_reduction_db: 8,
            thresh_lin: db_to_linear(-24.0),
            min_gain_lin: db_to_linear(-8.0),
            env_atk: ms_to_one_pole_coeff(1.5),
            env_rel: ms_to_one_pole_coeff(40.0),
            gain_atk: ms_to_one_pole_coeff(1.5),
            gain_rel: ms_to_one_pole_coeff(45.0),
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
        if self.cached_threshold_db != cfg.deesser_threshold_db {
            self.cached_threshold_db = cfg.deesser_threshold_db;
            self.thresh_lin = db_to_linear(f32::from(cfg.deesser_threshold_db));
        }
        if self.cached_max_reduction_db != cfg.deesser_max_reduction_db {
            self.cached_max_reduction_db = cfg.deesser_max_reduction_db;
            self.min_gain_lin = db_to_linear(-f32::from(cfg.deesser_max_reduction_db));
        }

        let thresh_lin = self.thresh_lin;
        let min_gain_lin = self.min_gain_lin;
        let env_atk = self.env_atk;
        let env_rel = self.env_rel;
        let gain_atk = self.gain_atk;
        let gain_rel = self.gain_rel;

        // Unity bandpass has `b1 == 0` and `b2 == -b0`; reuse `b0 * x` across `sib` and `z2`
        // and keep state pinned in registers across 16-frame chunks with denormal flushing.
        let b0 = self.bandpass.b0;
        let a1 = self.bandpass.a1;
        let a2 = self.bandpass.a2;
        let mut z1_l = self.bandpass.z1[0];
        let mut z2_l = self.bandpass.z2[0];
        let mut z1_r = self.bandpass.z1[1];
        let mut z2_r = self.bandpass.z2[1];
        let mut envelope = self.envelope;
        let mut gain = self.gain;

        for chunk in frames.chunks_mut(BIQUAD_FLUSH_CHUNK) {
            for slot in chunk.iter_mut() {
                let xl = slot[0];
                let xr = slot[1];
                let b0xl = b0 * xl;
                let b0xr = b0 * xr;
                let sib_l = b0xl + z1_l;
                let sib_r = b0xr + z1_r;
                z1_l = z2_l - a1 * sib_l;
                z2_l = -b0xl - a2 * sib_l;
                z1_r = z2_r - a1 * sib_r;
                z2_r = -b0xr - a2 * sib_r;

                let sib_level = fast_max(sib_l.abs(), sib_r.abs());
                let ec = if sib_level > envelope {
                    env_atk
                } else {
                    env_rel
                };
                envelope += (sib_level - envelope) * ec;

                // Exact 4:1 attenuation identity in linear domain (zero log10f, zero powf):
                // `10^(-0.75 * (20*log10(env) - thresh_db) / 20) == (thresh_lin / env)^(3/4)
                // == sqrt(r) * sqrt(sqrt(r))` clamped by `min_gain_lin`.
                let target_gain = if envelope > thresh_lin {
                    let r = thresh_lin / envelope;
                    let s = r.sqrt();
                    fast_max(s * s.sqrt(), min_gain_lin)
                } else {
                    1.0
                };

                let gc = if target_gain < gain {
                    gain_atk
                } else {
                    gain_rel
                };
                gain += (target_gain - gain) * gc;

                // Because `bandpass` has H(f0) = 1.0 + 0j and H(DC) = 0, subtracting
                // `(1 - gain) * sib` attenuates sibilance cleanly while preserving vocal body.
                let cut = 1.0 - gain;
                slot[0] = xl - cut * sib_l;
                slot[1] = xr - cut * sib_r;
            }
            z1_l = flush_denormal(z1_l);
            z2_l = flush_denormal(z2_l);
            z1_r = flush_denormal(z1_r);
            z2_r = flush_denormal(z2_r);
            envelope = flush_denormal(envelope);
        }

        self.bandpass.z1 = [z1_l, z1_r];
        self.bandpass.z2 = [z2_l, z2_r];
        self.envelope = envelope;
        self.gain = fast_clamp(gain, min_gain_lin, 1.0);
    }
}

/// Broadcast soft-knee vocal compressor with live gain-reduction metering.
struct BroadcastCompressor {
    gain_red_db: f32,
    was_enabled: bool,
    cached_attack_ms: u16,
    cached_release_ms: u16,
    cached_threshold_db: i8,
    cached_ratio_tenths: u8,
    cached_makeup_db_tenths: i16,
    attack_coeff: f32,
    release_coeff: f32,
    thresh_db: f32,
    knee_low_lin: f32,
    slope: f32,
    knee_coeff: f32,
    makeup_lin: f32,
}

impl BroadcastCompressor {
    const KNEE_DB: f32 = 6.0;
    const HALF_KNEE: f32 = Self::KNEE_DB * 0.5;
}

impl Default for BroadcastCompressor {
    fn default() -> Self {
        let thresh_db = -18.0_f32;
        let slope = (1.0_f32 / 3.5) - 1.0;
        Self {
            gain_red_db: 0.0,
            was_enabled: false,
            cached_attack_ms: 8,
            cached_release_ms: 140,
            cached_threshold_db: -18,
            cached_ratio_tenths: 35,
            cached_makeup_db_tenths: 30,
            attack_coeff: ms_to_one_pole_coeff(8.0),
            release_coeff: ms_to_one_pole_coeff(140.0),
            thresh_db,
            knee_low_lin: db_to_linear(thresh_db - Self::HALF_KNEE).max(1e-6),
            slope,
            knee_coeff: slope / (2.0 * Self::KNEE_DB),
            makeup_lin: db_to_linear(3.0),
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
        if self.cached_threshold_db != cfg.comp_threshold_db {
            self.cached_threshold_db = cfg.comp_threshold_db;
            self.thresh_db = f32::from(cfg.comp_threshold_db);
            self.knee_low_lin = db_to_linear(self.thresh_db - Self::HALF_KNEE).max(1e-6);
        }
        if self.cached_ratio_tenths != cfg.comp_ratio_tenths {
            self.cached_ratio_tenths = cfg.comp_ratio_tenths;
            let ratio = (f32::from(cfg.comp_ratio_tenths.max(10)) / 10.0).max(1.0);
            self.slope = (1.0 / ratio) - 1.0; // <= 0.0
            self.knee_coeff = self.slope / (2.0 * Self::KNEE_DB);
        }
        if self.cached_makeup_db_tenths != cfg.comp_makeup_db_tenths {
            self.cached_makeup_db_tenths = cfg.comp_makeup_db_tenths;
            self.makeup_lin = db_to_linear(f32::from(cfg.comp_makeup_db_tenths) / 10.0);
        }

        let thresh_db = self.thresh_db;
        let knee_low_lin = self.knee_low_lin;
        let slope = self.slope;
        let knee_coeff = self.knee_coeff;
        let makeup_lin = self.makeup_lin;
        let attack_coeff = self.attack_coeff;
        let release_coeff = self.release_coeff;

        let mut gain_red_db = self.gain_red_db;
        let mut min_gr_db = 0.0_f32;

        // Process in 32-frame chunks so data-parallel `fast_log2_f32` and `fast_exp2_f32` loops
        // auto-vectorize (4-wide SSE / 8-wide AVX2) around the tight scalar envelope recurrence,
        // and quiet chunks bypass both polynomials completely.
        const COMP_CHUNK: usize = 32;
        let mut levels = [0.0_f32; COMP_CHUNK];
        let mut target_gr = [0.0_f32; COMP_CHUNK];
        let mut gr_buf = [0.0_f32; COMP_CHUNK];

        for chunk in frames.chunks_mut(COMP_CHUNK) {
            let n = chunk.len();
            let mut max_level = 0.0_f32;
            for i in 0..n {
                let lv = fast_max(chunk[i][0].abs(), chunk[i][1].abs());
                levels[i] = lv;
                max_level = fast_max(max_level, lv);
            }

            if max_level <= knee_low_lin && gain_red_db >= -1e-6 {
                gain_red_db = 0.0;
                for slot in chunk.iter_mut() {
                    slot[0] *= makeup_lin;
                    slot[1] *= makeup_lin;
                }
                continue;
            }

            // Pass 1 (branchless, auto-vectorizable): compute target gain reduction in dB.
            // Equivalent to the 3-region 6 dB soft knee:
            //   u = clamp(over + HALF_KNEE, 0, KNEE_DB)
            //   excess = max(over - HALF_KNEE, 0)
            //   target_gr_db = knee_coeff * u^2 + slope * excess
            if max_level <= knee_low_lin {
                for slot in &mut target_gr[..n] {
                    *slot = 0.0;
                }
            } else {
                for i in 0..n {
                    let lv = fast_max(levels[i], 1e-6);
                    let in_db = fast_log2_f32(lv) * LOG2_TO_DB;
                    let over = in_db - thresh_db;
                    let u = fast_clamp(over + Self::HALF_KNEE, 0.0, Self::KNEE_DB);
                    let excess = fast_max(over - Self::HALF_KNEE, 0.0);
                    target_gr[i] = knee_coeff * (u * u) + slope * excess;
                }
            }

            // Pass 2 (4-cycle scalar one-pole envelope): attack/release smoothing.
            let mut chunk_min_gr = 0.0_f32;
            for i in 0..n {
                let tgr = target_gr[i];
                let coeff = if tgr < gain_red_db {
                    attack_coeff
                } else {
                    release_coeff
                };
                gain_red_db += (tgr - gain_red_db) * coeff;
                chunk_min_gr = fast_min(chunk_min_gr, gain_red_db);
                gr_buf[i] = gain_red_db;
            }
            gain_red_db = flush_denormal(gain_red_db);
            min_gr_db = fast_min(min_gr_db, chunk_min_gr);

            // Pass 3 (branchless, auto-vectorizable): convert smoothed GR dB to linear gain.
            if chunk_min_gr >= -1e-6 {
                for slot in chunk.iter_mut() {
                    slot[0] *= makeup_lin;
                    slot[1] *= makeup_lin;
                }
            } else {
                for i in 0..n {
                    let g = fast_exp2_f32(gr_buf[i] * DB_TO_LOG2) * makeup_lin;
                    chunk[i][0] *= g;
                    chunk[i][1] *= g;
                }
            }
        }

        self.gain_red_db = fast_min(flush_denormal(gain_red_db), 0.0);
        min_gr_db
    }
}

/// Fixed-capacity stack-allocated monotonic deque computing the exact sliding window maximum
/// over the last [`LIMITER_LOOKAHEAD_FRAMES`] samples in O(1) amortized time (zero heap allocs).
///
/// Uses wrapping `u32` sample indices so continuous operation past 24.85 hours @ 48 kHz stays
/// exact without discontinuities or overflow.
struct MonotonicPeakWindow {
    deque: [(u32, f32); LIMITER_DEQUE_CAP],
    head: usize,
    tail: usize,
    sample_idx: u32,
}

impl Default for MonotonicPeakWindow {
    fn default() -> Self {
        Self {
            deque: [(0, 0.0); LIMITER_DEQUE_CAP],
            head: 0,
            tail: 0,
            sample_idx: 0,
        }
    }
}

impl MonotonicPeakWindow {
    fn reset(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.sample_idx = 0;
    }

    /// Push one non-negative finite peak and return the exact maximum across the last
    /// [`LIMITER_LOOKAHEAD_FRAMES`] pushed samples.
    #[inline]
    fn push_and_max(&mut self, in_peak: f32) -> f32 {
        let idx = self.sample_idx;
        if self.head != self.tail {
            let (front_idx, _) = self.deque[self.head & LIMITER_DEQUE_MASK];
            if idx.wrapping_sub(front_idx) >= LIMITER_LOOKAHEAD_FRAMES as u32 {
                self.head = self.head.wrapping_add(1);
            }
        }
        while self.head != self.tail {
            let back_pos = self.tail.wrapping_sub(1) & LIMITER_DEQUE_MASK;
            if self.deque[back_pos].1 <= in_peak {
                self.tail = self.tail.wrapping_sub(1);
            } else {
                break;
            }
        }
        self.deque[self.tail & LIMITER_DEQUE_MASK] = (idx, in_peak);
        self.tail = self.tail.wrapping_add(1);
        self.sample_idx = idx.wrapping_add(1);
        self.deque[self.head & LIMITER_DEQUE_MASK].1
    }
}

/// "Clipguard-style" 2 ms lookahead soft-knee brickwall anti-clip limiter.
///
/// Guarantees output strictly respects `ceiling_db` even on sudden +18 dB vocal screams or laughs
/// without harsh digital clipping distortion.
struct ClipguardLimiter {
    delay: [[f32; 2]; LIMITER_LOOKAHEAD_FRAMES],
    peak_window: MonotonicPeakWindow,
    write_pos: usize,
    /// Remaining frames until the last over-ceiling sample has exited `delay` (`0..=96`).
    delay_hot: usize,
    /// Whether `peak_window` currently mirrors the 96 frames in `delay`.
    peak_window_synced: bool,
    gain: f32,
    was_enabled: bool,
    cached_ceiling_db_tenths: i16,
    ceiling: f32,
    atk_coeff: f32,
    rel_coeff: f32,
}

impl Default for ClipguardLimiter {
    fn default() -> Self {
        Self {
            delay: [[0.0; 2]; LIMITER_LOOKAHEAD_FRAMES],
            peak_window: MonotonicPeakWindow::default(),
            write_pos: 0,
            delay_hot: 0,
            peak_window_synced: true,
            gain: 1.0,
            was_enabled: false,
            cached_ceiling_db_tenths: -10,
            ceiling: db_to_linear(-1.0).clamp(0.1, 0.99),
            // Reach full attenuation within the 2 ms lookahead window; release smoothly over 65 ms.
            atk_coeff: ms_to_one_pole_coeff(0.5),
            rel_coeff: ms_to_one_pole_coeff(65.0),
        }
    }
}

impl ClipguardLimiter {
    /// Re-seed `peak_window` chronologically from the 96 frames currently stored in `delay`.
    fn rebuild_peak_window_from_delay(&mut self) {
        self.peak_window.reset();
        for &[l, r] in &self.delay[self.write_pos..] {
            let _ = self.peak_window.push_and_max(fast_max(l.abs(), r.abs()));
        }
        for &[l, r] in &self.delay[..self.write_pos] {
            let _ = self.peak_window.push_and_max(fast_max(l.abs(), r.abs()));
        }
        self.peak_window_synced = true;
    }

    /// Pure delay-line shift when the entire block and delay buffer stay strictly below ceiling
    /// and `gain == 1.0` (exact bit-for-bit identity to sample-by-sample passthrough).
    fn delay_passthrough(&mut self, frames: &mut [[f32; 2]]) {
        let len = frames.len();
        if len >= LIMITER_LOOKAHEAD_FRAMES {
            // Save the last 96 incoming frames, shift earlier frames forward by 96, and emit the
            // 96 buffered frames (linearized from `write_pos`) into `frames[0..96]`.
            let mut next_delay = [[0.0_f32; 2]; LIMITER_LOOKAHEAD_FRAMES];
            next_delay.copy_from_slice(&frames[len - LIMITER_LOOKAHEAD_FRAMES..]);
            frames.copy_within(0..len - LIMITER_LOOKAHEAD_FRAMES, LIMITER_LOOKAHEAD_FRAMES);
            let tail_len = LIMITER_LOOKAHEAD_FRAMES - self.write_pos;
            frames[..tail_len].copy_from_slice(&self.delay[self.write_pos..]);
            frames[tail_len..LIMITER_LOOKAHEAD_FRAMES]
                .copy_from_slice(&self.delay[..self.write_pos]);
            self.delay = next_delay;
            self.write_pos = 0;
        } else {
            let mut write_pos = self.write_pos;
            for slot in frames.iter_mut() {
                std::mem::swap(slot, &mut self.delay[write_pos]);
                write_pos += 1;
                if write_pos == LIMITER_LOOKAHEAD_FRAMES {
                    write_pos = 0;
                }
            }
            self.write_pos = write_pos;
        }
        self.peak_window_synced = false;
    }

    /// Process in-place and return peak limiter gain reduction in dB (`<= 0.0`).
    fn process(&mut self, cfg: &MicDspConfig, frames: &mut [[f32; 2]]) -> f32 {
        if !cfg.limiter_enabled {
            self.was_enabled = false;
            return 0.0;
        }
        sanitize_block_in_place(frames);
        if !self.was_enabled {
            self.delay = [[0.0; 2]; LIMITER_LOOKAHEAD_FRAMES];
            self.peak_window.reset();
            self.write_pos = 0;
            self.delay_hot = 0;
            self.peak_window_synced = true;
            self.gain = 1.0;
            self.was_enabled = true;
        }
        if self.cached_ceiling_db_tenths != cfg.limiter_ceiling_db_tenths {
            let prev_ceiling = self.ceiling;
            self.cached_ceiling_db_tenths = cfg.limiter_ceiling_db_tenths;
            self.ceiling =
                db_to_linear(f32::from(cfg.limiter_ceiling_db_tenths) / 10.0).clamp(0.1, 0.99);
            if self.ceiling < prev_ceiling {
                // Ceiling lowered live: re-check delayed frames that were previously below ceiling.
                self.delay_hot = LIMITER_LOOKAHEAD_FRAMES;
                self.rebuild_peak_window_from_delay();
            }
        }

        let ceiling = self.ceiling;

        // Fast path: when no delayed sample exceeds `ceiling`, `gain` is at unity, and the entire
        // incoming block stays `<= ceiling`, limiting is strictly unity across the whole block.
        if self.delay_hot == 0 && self.gain >= 0.999_999 {
            let mut block_peak = 0.0_f32;
            for &[l, r] in frames.iter() {
                block_peak = fast_max(block_peak, fast_max(l.abs(), r.abs()));
            }
            if block_peak <= ceiling {
                self.gain = 1.0;
                self.delay_passthrough(frames);
                return 0.0;
            }
        }

        // If we came from the below-ceiling fast path, every sample currently in `delay` has
        // peak <= `ceiling`, so starting `peak_window` empty produces exact over-ceiling maxima.
        if !self.peak_window_synced {
            self.peak_window.reset();
            self.peak_window_synced = true;
        }

        let atk_coeff = self.atk_coeff;
        let rel_coeff = self.rel_coeff;
        let mut write_pos = self.write_pos;
        let mut delay_hot = self.delay_hot;
        let mut gain = self.gain;
        let mut min_gain = 1.0_f32;

        for slot in frames.iter_mut() {
            let incoming = *slot;
            let in_peak = fast_max(incoming[0].abs(), incoming[1].abs());
            if in_peak > ceiling {
                delay_hot = LIMITER_LOOKAHEAD_FRAMES;
            } else {
                delay_hot = delay_hot.saturating_sub(1);
            }

            let delayed = self.delay[write_pos];
            self.delay[write_pos] = incoming;
            write_pos += 1;
            if write_pos == LIMITER_LOOKAHEAD_FRAMES {
                write_pos = 0;
            }

            let window_max = self.peak_window.push_and_max(in_peak);

            let target_gain = if window_max > ceiling {
                ceiling / window_max
            } else {
                1.0
            };
            let coeff = if target_gain < gain {
                atk_coeff
            } else {
                rel_coeff
            };
            gain += (target_gain - gain) * coeff;

            // Brickwall safety guarantee on the delayed output sample.
            let delayed_peak = fast_max(delayed[0].abs(), delayed[1].abs());
            let effective_gain = if delayed_peak * gain > ceiling {
                let brick = ceiling / delayed_peak;
                gain = fast_min(gain, brick);
                brick
            } else {
                gain
            };
            min_gain = fast_min(min_gain, effective_gain);

            slot[0] = fast_clamp(delayed[0] * effective_gain, -ceiling, ceiling);
            slot[1] = fast_clamp(delayed[1] * effective_gain, -ceiling, ceiling);
        }

        self.write_pos = write_pos;
        self.delay_hot = delay_hot;
        self.gain = fast_clamp(gain, 1e-6, 1.0);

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

        sanitize_block_in_place(frames);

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
    cached_threshold_db: i8,
    cached_duck_amount_db: u8,
    attack_coeff: f32,
    release_coeff: f32,
    open_thresh: f32,
    close_thresh: f32,
    duck_target_gain: f32,
    env_atk: f32,
    env_rel: f32,
}

impl Default for ActiveAutoDuckState {
    fn default() -> Self {
        Self {
            envelope: 0.0,
            gain: 1.0,
            hold_samples_left: 0,
            cached_attack_ms: 25,
            cached_release_ms: 350,
            cached_threshold_db: -32,
            cached_duck_amount_db: 10,
            attack_coeff: ms_to_one_pole_coeff(25.0),
            release_coeff: ms_to_one_pole_coeff(350.0),
            open_thresh: db_to_linear(-32.0),
            close_thresh: db_to_linear(-35.0),
            duck_target_gain: db_to_linear(-10.0).clamp(0.05, 1.0),
            env_atk: ms_to_one_pole_coeff(3.0),
            env_rel: ms_to_one_pole_coeff(30.0),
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
        sys_frames: Option<&mut [[f32; 2]]>,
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
        if st.cached_threshold_db != cfg.threshold_db {
            st.cached_threshold_db = cfg.threshold_db;
            let thresh_db = f32::from(cfg.threshold_db);
            st.open_thresh = db_to_linear(thresh_db);
            st.close_thresh = db_to_linear(thresh_db - 3.0);
        }
        if st.cached_duck_amount_db != cfg.duck_amount_db {
            st.cached_duck_amount_db = cfg.duck_amount_db;
            st.duck_target_gain = db_to_linear(-f32::from(cfg.duck_amount_db)).clamp(0.05, 1.0);
        }

        let mic_needs_sanitize = mic_transmitting && has_subnormal_or_non_finite(mic_frames);

        #[derive(Clone, Copy)]
        struct DuckStep {
            open_thresh: f32,
            close_thresh: f32,
            duck_target_gain: f32,
            env_atk: f32,
            env_rel: f32,
            attack_coeff: f32,
            release_coeff: f32,
            envelope: f32,
            gain: f32,
            hold_samples_left: u32,
            min_gain: f32,
        }

        impl DuckStep {
            #[inline]
            fn advance(&mut self, level: f32) -> f32 {
                let ec = if level > self.envelope {
                    self.env_atk
                } else {
                    self.env_rel
                };
                self.envelope += (level - self.envelope) * ec;

                let target_gain = if self.envelope >= self.open_thresh {
                    self.hold_samples_left = DUCK_HOLD_SAMPLES;
                    self.duck_target_gain
                } else if self.hold_samples_left > 0 {
                    if self.envelope >= self.close_thresh {
                        self.hold_samples_left = DUCK_HOLD_SAMPLES;
                    } else {
                        self.hold_samples_left -= 1;
                    }
                    self.duck_target_gain
                } else {
                    1.0
                };

                let gc = if target_gain < self.gain {
                    self.attack_coeff
                } else {
                    self.release_coeff
                };
                self.gain += (target_gain - self.gain) * gc;
                self.min_gain = fast_min(self.min_gain, self.gain);
                self.gain
            }
        }

        let mut step = DuckStep {
            open_thresh: st.open_thresh,
            close_thresh: st.close_thresh,
            duck_target_gain: st.duck_target_gain,
            env_atk: st.env_atk,
            env_rel: st.env_rel,
            attack_coeff: st.attack_coeff,
            release_coeff: st.release_coeff,
            envelope: st.envelope,
            gain: st.gain,
            hold_samples_left: st.hold_samples_left,
            min_gain: 1.0,
        };

        let sample_level = |ml: f32, mr: f32| -> f32 {
            if !mic_transmitting {
                0.0
            } else if !mic_needs_sanitize {
                fast_max(ml.abs(), mr.abs())
            } else {
                let l = if is_subnormal_or_non_finite(ml) {
                    0.0
                } else {
                    ml.abs()
                };
                let r = if is_subnormal_or_non_finite(mr) {
                    0.0
                } else {
                    mr.abs()
                };
                fast_max(l, r)
            }
        };

        if let Some(sys) = sys_frames {
            sanitize_block_in_place(sys);
            let common = mic_frames.len().min(sys.len());
            for (&[ml, mr], slot) in mic_frames[..common].iter().zip(sys[..common].iter_mut()) {
                let g = step.advance(sample_level(ml, mr));
                slot[0] *= g;
                slot[1] *= g;
            }
            for &[ml, mr] in &mic_frames[common..] {
                let _ = step.advance(sample_level(ml, mr));
            }
        } else {
            for &[ml, mr] in mic_frames {
                let _ = step.advance(sample_level(ml, mr));
            }
        }

        st.envelope = flush_denormal(step.envelope);
        st.gain = fast_clamp(step.gain, 0.0, 1.0);
        st.hold_samples_left = step.hold_samples_left;

        let atten_db = if step.min_gain >= 0.999 {
            0.0
        } else {
            linear_to_db(step.min_gain).min(0.0)
        };
        DuckTelemetry {
            end_gain: st.gain,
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

    #[test]
    fn fast_log2_and_exp2_meet_audio_accuracy_and_edge_bounds() {
        // Exact integer powers of two.
        for exp in -20_i32..=4 {
            let x = 2.0_f32.powi(exp);
            assert!(
                (fast_log2_f32(x) - (exp as f32)).abs() < 1e-6,
                "fast_log2_f32(2^{exp}) mismatch: {}",
                fast_log2_f32(x)
            );
            assert!(
                (fast_exp2_f32(exp as f32) - x).abs() <= x * 1e-6,
                "fast_exp2_f32({exp}) mismatch: {}",
                fast_exp2_f32(exp as f32)
            );
        }

        // Dense sweep across -120 dBFS .. +24 dBFS (0.05 dB steps).
        let mut max_log_db_err = 0.0_f32;
        let mut max_exp_rel_err = 0.0_f32;
        let mut max_exp_db_err = 0.0_f32;
        for step in -2400_i32..=480 {
            let db = (step as f32) * 0.05;
            let lin = db_to_linear(db);

            let approx_db = fast_log2_f32(lin) * LOG2_TO_DB;
            let exact_db = 20.0 * lin.log10();
            max_log_db_err = max_log_db_err.max((approx_db - exact_db).abs());

            let approx_lin = fast_exp2_f32(db * DB_TO_LOG2);
            let rel = (approx_lin - lin).abs() / lin;
            max_exp_rel_err = max_exp_rel_err.max(rel);
            let exp_db_err = (20.0 * (approx_lin / lin).log10()).abs();
            max_exp_db_err = max_exp_db_err.max(exp_db_err);
        }
        assert!(
            max_log_db_err < 1e-3,
            "fast_log2_f32 max error {max_log_db_err:.6} dB exceeded 1e-3 dB"
        );
        assert!(
            max_exp_rel_err < 1e-5 && max_exp_db_err < 1e-4,
            "fast_exp2_f32 max error rel={max_exp_rel_err:.2e}, db={max_exp_db_err:.6} dB"
        );

        // Edge / hostile inputs: strictly finite, never NaN/Inf/subnormal.
        let hostile = [
            0.0_f32,
            -0.0,
            -1.0,
            -1e6,
            f32::MIN_POSITIVE * 0.5,
            f32::MIN_POSITIVE,
            f32::MAX,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];
        for &v in &hostile {
            let l = fast_log2_f32(v);
            assert!(l.is_finite(), "fast_log2_f32({v}) was not finite: {l}");
            let e = fast_exp2_f32(v);
            assert!(
                e.is_finite() && e >= f32::MIN_POSITIVE,
                "fast_exp2_f32({v}) was not finite normal positive: {e}"
            );
        }
    }

    #[test]
    fn deesser_linear_identity_matches_log_pow_reference() {
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Broadcast);
        cfg.deesser_enabled = true;
        cfg.deesser_freq_hz = 6500;
        cfg.deesser_threshold_db = -24;
        cfg.deesser_max_reduction_db = 8;

        let mut fast = SplitBandDeEsser::default();
        let mut ref_bp = StereoBiquad::identity();
        ref_bp.set_band_pass_unity(6500.0, 2.0);
        let thresh_db = f32::from(cfg.deesser_threshold_db);
        let max_red_db = f32::from(cfg.deesser_max_reduction_db);
        let env_atk = ms_to_one_pole_coeff(1.5);
        let env_rel = ms_to_one_pole_coeff(40.0);
        let gain_atk = ms_to_one_pole_coeff(1.5);
        let gain_rel = ms_to_one_pole_coeff(45.0);
        let mut ref_env = 0.0_f32;
        let mut ref_gain = 1.0_f32;

        let mut max_err = 0.0_f32;
        for block in 0..40 {
            let sib_amp = match block % 4 {
                0 => db_to_linear(-6.0),  // hits max_reduction clamp
                1 => db_to_linear(-16.0), // active 4:1 region
                2 => db_to_linear(-32.0), // below threshold
                _ => 0.0,                 // silence tail
            };
            let input: Vec<[f32; 2]> = (0..480)
                .map(|i| {
                    let t = ((block * 480 + i) as f32) / SAMPLE_RATE_F32;
                    let s = 0.2 * (TAU * 220.0 * t).sin() + sib_amp * (TAU * 6500.0 * t).sin();
                    [s, s * 0.85]
                })
                .collect();

            let mut out_fast = input.clone();
            fast.process(&cfg, &mut out_fast);

            let mut out_ref = input;
            for slot in &mut out_ref {
                let x = *slot;
                let mut sib = [*slot];
                ref_bp.process_block_in_place(&mut sib);
                let sib = sib[0];
                let sib_level = sib[0].abs().max(sib[1].abs());
                let ec = if sib_level > ref_env {
                    env_atk
                } else {
                    env_rel
                };
                ref_env += (sib_level - ref_env) * ec;
                let sib_db = linear_to_db(ref_env);
                let target_gain = if sib_db > thresh_db {
                    let red_db = ((sib_db - thresh_db) * 0.75).min(max_red_db);
                    db_to_linear(-red_db)
                } else {
                    1.0
                };
                let gc = if target_gain < ref_gain {
                    gain_atk
                } else {
                    gain_rel
                };
                ref_gain += (target_gain - ref_gain) * gc;
                let cut = 1.0 - ref_gain;
                slot[0] = x[0] - cut * sib[0];
                slot[1] = x[1] - cut * sib[1];
            }
            ref_env = flush_denormal(ref_env);

            for (a, b) in out_fast.iter().zip(out_ref.iter()) {
                max_err = max_err.max((a[0] - b[0]).abs()).max((a[1] - b[1]).abs());
            }
        }
        assert!(
            max_err < 1e-5,
            "de-esser linear identity drifted from log/pow reference: max_err={max_err:.3e}"
        );
    }

    #[test]
    fn monotonic_peak_window_matches_naive_reference_including_u32_wraparound() {
        let mut peaks = Vec::with_capacity(2400);
        // 150 Hz decaying bursts (repeatedly evicts current window maximum).
        for i in 0..800 {
            let t = ((i % 200) as f32) / SAMPLE_RATE_F32;
            peaks.push((2.0 * (-t * 250.0).exp() * (TAU * 150.0 * t).sin()).abs());
        }
        // 80 Hz low-frequency envelope + plateaus + deterministic pseudo-random spikes.
        let mut rng = 0x1234_5678_u32;
        for i in 0..1600 {
            let v = if i % 250 < 120 {
                let t = (i as f32) / SAMPLE_RATE_F32;
                (TAU * 80.0 * t).sin().abs()
            } else if i % 250 < 150 {
                0.75
            } else if i % 250 < 180 {
                0.0
            } else {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                ((rng & 0xffff) as f32) / 32768.0
            };
            peaks.push(v);
        }

        for start_idx in [0_u32, u32::MAX - 40] {
            let mut win = MonotonicPeakWindow {
                sample_idx: start_idx,
                ..MonotonicPeakWindow::default()
            };
            let mut ring = [0.0_f32; LIMITER_LOOKAHEAD_FRAMES];
            let mut pos = 0_usize;

            for (step, &p) in peaks.iter().enumerate() {
                ring[pos] = p;
                pos = (pos + 1) % LIMITER_LOOKAHEAD_FRAMES;
                let naive_max = ring.iter().copied().fold(0.0_f32, f32::max);
                let deque_max = win.push_and_max(p);
                assert_eq!(
                    deque_max.to_bits(),
                    naive_max.to_bits(),
                    "sliding max mismatch at step={step} (start_idx={start_idx}): deque={deque_max}, naive={naive_max}"
                );
            }
        }

        // Verify ClipguardLimiter respects a live ceiling drop immediately after a short (<96)
        // block exiting the below-ceiling fast path.
        let mut limiter = ClipguardLimiter::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Flat);
        cfg.limiter_enabled = true;
        cfg.limiter_ceiling_db_tenths = -10; // ~0.891
        let mut quiet = vec![[0.75_f32, 0.75_f32]; 480];
        assert_eq!(limiter.process(&cfg, &mut quiet), 0.0);

        let mut short_spike = vec![[0.95_f32, 0.95_f32]; 16];
        let _ = limiter.process(&cfg, &mut short_spike);

        cfg.limiter_ceiling_db_tenths = -60; // -6.0 dBFS (~0.501)
        let lower_ceiling = db_to_linear(-6.0);
        let mut after_drop = vec![[0.4_f32, 0.4_f32]; 480];
        let gr = limiter.process(&cfg, &mut after_drop);
        assert!(
            gr < -2.0,
            "expected limiter attenuation after live ceiling drop, got {gr:.2} dB"
        );
        for &[l, r] in &after_drop {
            assert!(
                l.is_finite()
                    && r.is_finite()
                    && l.abs() <= lower_ceiling + 1e-5
                    && r.abs() <= lower_ceiling + 1e-5,
                "limiter breached lowered ceiling {lower_ceiling:.4}: [{l}, {r}]"
            );
        }
    }

    #[test]
    fn dsp_rack_and_ducker_handle_nan_inf_subnormal_and_extreme_inputs_cleanly() {
        let mut rack = MicDspRack::default();
        let mut cfg = MicDspConfig::for_preset(MicDspPreset::Broadcast);
        cfg.gate_enabled = true;
        let ceiling = db_to_linear(f32::from(cfg.limiter_ceiling_db_tenths) / 10.0);

        let mut ducker = AutoDucker::default();
        let duck_cfg = AutoDuckConfig {
            enabled: true,
            ..AutoDuckConfig::default()
        };

        let sub = f32::MIN_POSITIVE * 0.5;
        let hostile_values = [
            0.0_f32,
            sub,
            -sub,
            1e6,
            -1e6,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
        ];

        // Feed hostile samples through the entire 6-stage rack and AutoDucker.
        for &val in &hostile_values {
            let mut mic = vec![[val, -val]; 480];
            let tel = rack.process_10ms_48k(&cfg, &mut mic);
            assert!(
                tel.gain_reduction_db.is_finite() && tel.gain_reduction_db <= 0.0,
                "invalid rack telemetry on input {val}: {:?}",
                tel
            );
            for &[l, r] in &mic {
                assert!(
                    l.is_finite() && r.is_finite(),
                    "non-finite rack output on input {val}: [{l}, {r}]"
                );
                assert!(
                    l.abs() <= ceiling + 1e-4 && r.abs() <= ceiling + 1e-4,
                    "rack output exceeded ceiling {ceiling:.4} on input {val}: [{l}, {r}]"
                );
            }

            let raw_mic = vec![[val, val]; 480];
            let mut sys = vec![[val, 0.25]; 480];
            let dtel = ducker.process_10ms_48k(&duck_cfg, &raw_mic, true, Some(&mut sys));
            assert!(
                dtel.end_gain.is_finite()
                    && (0.0..=1.0).contains(&dtel.end_gain)
                    && dtel.attenuation_db.is_finite()
                    && dtel.attenuation_db <= 0.0,
                "invalid ducker telemetry on input {val}: {:?}",
                dtel
            );
            assert!(
                sys.iter().all(|f| f[0].is_finite() && f[1].is_finite()),
                "non-finite ducker sys output on input {val}"
            );
            let dtel_none = ducker.process_10ms_48k(&duck_cfg, &raw_mic, true, None);
            assert!(dtel_none.end_gain.is_finite() && dtel_none.attenuation_db.is_finite());
        }

        // Loud burst followed by long silence tail: verify zero subnormals remain in IIR/envelope state.
        for tick in 0..5 {
            let mut burst = sine_block(6500.0, 0.8, tick * 480, 480);
            let _ = rack.process_10ms_48k(&cfg, &mut burst);
        }
        let mut silence = vec![[0.0_f32; 2]; 480];
        for _ in 0..100 {
            silence.fill([0.0; 2]);
            let _ = rack.process_10ms_48k(&cfg, &mut silence);
            assert!(
                silence
                    .iter()
                    .all(|&[l, r]| !is_subnormal_or_non_finite(l) && !is_subnormal_or_non_finite(r)),
                "subnormal or non-finite leaked into silence tail output"
            );
        }
        let st = rack.state.as_ref().expect("active state");
        for bq in std::iter::once(&st.hpf)
            .chain(st.eq.filters.iter())
            .chain(std::iter::once(&st.deesser.bandpass))
        {
            for &v in bq.z1.iter().chain(bq.z2.iter()) {
                assert!(
                    !is_subnormal_or_non_finite(v),
                    "subnormal biquad state: {v:e}"
                );
            }
        }
        for v in [
            st.gate.envelope,
            st.deesser.envelope,
            st.compressor.gain_red_db,
        ] {
            assert!(
                !is_subnormal_or_non_finite(v),
                "subnormal envelope state: {v:e}"
            );
        }

        // Verify full recovery on subsequent normal speech.
        let mut recovery = sine_block(1000.0, 0.25, 0, 480);
        for tick in 0..10 {
            recovery = sine_block(1000.0, 0.25, tick * 480, 480);
            let _ = rack.process_10ms_48k(&cfg, &mut recovery);
        }
        let peak = recovery
            .iter()
            .fold(0.0_f32, |acc, &[l, r]| acc.max(l.abs()).max(r.abs()));
        assert!(
            peak.is_finite() && peak > 0.05 && peak <= ceiling + 1e-4,
            "rack failed to recover cleanly after hostile inputs: peak={peak}"
        );
    }
}
