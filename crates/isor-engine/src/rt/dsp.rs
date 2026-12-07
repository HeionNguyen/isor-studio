//! Zero-allocation, `NaN`/`Inf`-immune real-time DSP primitives (`ZDF SVF`, `2x` oversampling, PolyBLEP, ADSR).

use core::f32::consts::PI;

/// Minimum threshold below which subnormal/denormal float states are flushed to exact `0.0`.
pub const DENORMAL_FLOOR: f32 = 1.0e-20;

/// Flushes non-finite and subnormal magnitudes (`< 1e-20`) to exact `0.0`.
#[inline]
#[must_use]
pub fn flush_denormal(x: f32) -> f32 {
    if x.is_finite() && x.abs() >= DENORMAL_FLOOR {
        x
    } else {
        0.0
    }
}

/// Sanitizes an output audio sample against `NaN`, `Inf`, and runaway excursion.
#[inline]
#[must_use]
pub fn sanitize_rt(x: f32) -> f32 {
    if x.is_finite() {
        if x.abs() < DENORMAL_FLOOR {
            0.0
        } else {
            x.clamp(-16.0, 16.0)
        }
    } else {
        0.0
    }
}

/// Safe decibel-to-linear gain conversion (`<= -96 dB` maps to `0.0`, clamped at `+36 dB`).
#[inline]
#[must_use]
pub fn rt_db_to_linear(db: f32) -> f32 {
    if !db.is_finite() || db <= -96.0 {
        0.0
    } else {
        10.0_f32.powf(db.min(36.0) * 0.05)
    }
}

/// Equal-temperament MIDI pitch (with fractional semitone offset) to Hz.
#[inline]
#[must_use]
pub fn midi_note_to_hz(note_f32: f32) -> f32 {
    let clamped = if note_f32.is_finite() {
        note_f32.clamp(-24.0, 144.0)
    } else {
        60.0
    };
    440.0 * 2.0_f32.powf((clamped - 69.0) * (1.0 / 12.0))
}

/// Fractional Hermite 4-point interpolation over a mono PCM slice (non-looped, zero out-of-bounds).
#[inline]
#[must_use]
pub fn sample_hermite_clamped(buf: &[f32], pos: f64) -> f32 {
    let len = buf.len();
    if len == 0 || !pos.is_finite() || pos < 0.0 {
        return 0.0;
    }
    let idx0 = pos as usize;
    if idx0 >= len {
        return 0.0;
    }
    let frac = (pos - (idx0 as f64)) as f32;
    let xm1 = if idx0 > 0 { buf[idx0 - 1] } else { buf[0] };
    let x0 = buf[idx0];
    let x1 = if idx0 + 1 < len { buf[idx0 + 1] } else { 0.0 };
    let x2 = if idx0 + 2 < len { buf[idx0 + 2] } else { 0.0 };

    let c = (x1 - xm1) * 0.5;
    let v = x0 - x1;
    let w = c + v;
    let a = w + v + (x2 - x0) * 0.5;
    let b_neg = w + a;
    (((a * frac) - b_neg) * frac + c) * frac + x0
}

/// Fractional linear interpolation inside a looped segment `[loop_start, loop_end)`.
#[inline]
#[must_use]
pub fn sample_linear_looped(buf: &[f32], pos: f64, loop_start: usize, loop_end: usize) -> f32 {
    let len = buf.len();
    if len == 0 || !pos.is_finite() || pos < 0.0 {
        return 0.0;
    }
    let i0 = (pos as usize).min(len - 1);
    let frac = (pos - (i0 as f64)) as f32;
    let next_i = if loop_end > loop_start && loop_end <= len && i0 + 1 >= loop_end {
        loop_start.min(len - 1)
    } else if i0 + 1 < len {
        i0 + 1
    } else {
        i0
    };
    let s0 = buf[i0];
    let s1 = buf[next_i];
    s0 + (s1 - s0) * frac
}

// ---------------------------------------------------------------------------
// Cytomic Zero-Delay Feedback Trapezoidal State Variable Filter (`ZdfSvf`)
// ---------------------------------------------------------------------------

/// Filter response topology for [`StereoZdfSvf`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SvfResponse {
    LowPass,
    BandPass,
    HighPass,
    LowShelf,
    PeakingBell,
    HighShelf,
}

/// Unconditionally stable 2-pole stereo Zero-Delay Feedback Trapezoidal SVF (Cytomic / Simper).
#[derive(Copy, Clone, Debug)]
pub struct StereoZdfSvf {
    a1: f32,
    a2: f32,
    a3: f32,
    m0: f32,
    m1: f32,
    m2: f32,
    ic1eq_l: f32,
    ic2eq_l: f32,
    ic1eq_r: f32,
    ic2eq_r: f32,
}

impl Default for StereoZdfSvf {
    fn default() -> Self {
        Self::passthrough()
    }
}

impl StereoZdfSvf {
    /// Identity passthrough filter (`out == in`).
    #[must_use]
    pub const fn passthrough() -> Self {
        Self {
            a1: 0.0,
            a2: 0.0,
            a3: 0.0,
            m0: 1.0,
            m1: 0.0,
            m2: 0.0,
            ic1eq_l: 0.0,
            ic2eq_l: 0.0,
            ic1eq_r: 0.0,
            ic2eq_r: 0.0,
        }
    }

    /// Recomputes ZDF SVF coefficients safely without clearing filter state (`cutoff < 0.45 * sr`).
    pub fn set_coeffs(
        &mut self,
        response: SvfResponse,
        sample_rate: f32,
        freq_hz: f32,
        q: f32,
        gain_db: f32,
    ) {
        let sr = if sample_rate.is_finite() && sample_rate > 100.0 {
            sample_rate
        } else {
            48_000.0
        };
        let fc = if freq_hz.is_finite() {
            freq_hz.clamp(10.0, 0.445 * sr)
        } else {
            1_000.0_f32.min(0.445 * sr)
        };
        let safe_q = if q.is_finite() {
            q.clamp(0.15, 18.0)
        } else {
            0.707_106_77
        };
        let safe_db = if gain_db.is_finite() {
            gain_db.clamp(-36.0, 36.0)
        } else {
            0.0
        };

        let a = 10.0_f32.powf(safe_db / 40.0);
        let raw_g = (PI * (fc / sr)).tan();

        match response {
            SvfResponse::LowPass => {
                let g = raw_g;
                let k = 1.0 / safe_q;
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = 0.0;
                self.m1 = 0.0;
                self.m2 = 1.0;
            }
            SvfResponse::BandPass => {
                let g = raw_g;
                let k = 1.0 / safe_q;
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = 0.0;
                self.m1 = 1.0;
                self.m2 = 0.0;
            }
            SvfResponse::HighPass => {
                let g = raw_g;
                let k = 1.0 / safe_q;
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = 1.0;
                self.m1 = -k;
                self.m2 = -1.0;
            }
            SvfResponse::PeakingBell => {
                let g = raw_g;
                let k = 1.0 / (safe_q * a).max(1e-4);
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = 1.0;
                self.m1 = k * (a * a - 1.0);
                self.m2 = 0.0;
            }
            SvfResponse::LowShelf => {
                let g = raw_g / a.sqrt().max(1e-3);
                let k = 1.0 / safe_q;
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = 1.0;
                self.m1 = k * (a - 1.0);
                self.m2 = a * a - 1.0;
            }
            SvfResponse::HighShelf => {
                let g = raw_g * a.sqrt().max(1e-3);
                let k = 1.0 / safe_q;
                let a1 = 1.0 / (1.0 + g * (g + k));
                let a2 = g * a1;
                let a3 = g * a2;
                self.a1 = a1;
                self.a2 = a2;
                self.a3 = a3;
                self.m0 = a * a;
                self.m1 = k * (1.0 - a) * a;
                self.m2 = 1.0 - a * a;
            }
        }
    }

    /// Resets integrator memories to zero.
    #[inline]
    pub fn reset(&mut self) {
        self.ic1eq_l = 0.0;
        self.ic2eq_l = 0.0;
        self.ic1eq_r = 0.0;
        self.ic2eq_r = 0.0;
    }

    /// Processes a single stereo frame `(left, right)`.
    #[inline]
    #[must_use]
    pub fn tick_stereo(&mut self, in_l: f32, in_r: f32) -> (f32, f32) {
        let v0_l = flush_denormal(in_l);
        let v3_l = v0_l - self.ic2eq_l;
        let v1_l = self.a1 * self.ic1eq_l + self.a2 * v3_l;
        let v2_l = self.ic2eq_l + self.a2 * self.ic1eq_l + self.a3 * v3_l;
        self.ic1eq_l = flush_denormal(2.0 * v1_l - self.ic1eq_l);
        self.ic2eq_l = flush_denormal(2.0 * v2_l - self.ic2eq_l);
        let out_l = self.m0 * v0_l + self.m1 * v1_l + self.m2 * v2_l;

        let v0_r = flush_denormal(in_r);
        let v3_r = v0_r - self.ic2eq_r;
        let v1_r = self.a1 * self.ic1eq_r + self.a2 * v3_r;
        let v2_r = self.ic2eq_r + self.a2 * self.ic1eq_r + self.a3 * v3_r;
        self.ic1eq_r = flush_denormal(2.0 * v1_r - self.ic1eq_r);
        self.ic2eq_r = flush_denormal(2.0 * v2_r - self.ic2eq_r);
        let out_r = self.m0 * v0_r + self.m1 * v1_r + self.m2 * v2_r;

        (sanitize_rt(out_l), sanitize_rt(out_r))
    }

    /// Processes stereo slices in place.
    #[inline]
    pub fn process_slices(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        for i in 0..n {
            let (l, r) = self.tick_stereo(left[i], right[i]);
            left[i] = l;
            right[i] = r;
        }
    }
}

/// Per-voice mono 4-pole (`24 dB/oct`) cascaded ZDF SVF for `IsorPoly`.
#[derive(Copy, Clone, Debug, Default)]
pub struct MonoZdfLadder4Pole {
    s1_ic1: f32,
    s1_ic2: f32,
    s2_ic1: f32,
    s2_ic2: f32,
}

impl MonoZdfLadder4Pole {
    pub const IDLE: Self = Self {
        s1_ic1: 0.0,
        s1_ic2: 0.0,
        s2_ic1: 0.0,
        s2_ic2: 0.0,
    };

    #[inline]
    pub fn reset(&mut self) {
        *self = Self::IDLE;
    }

    /// Steps 2 cascaded 2-pole ZDF SVF stages (`mode`: `0 = LP24`, `1 = BP`, `2 = HP24`).
    /// `resonance` in `0.0..=0.96` is distributed safely so high resonance sings without blowing up.
    #[inline]
    #[must_use]
    pub fn tick(&mut self, input: f32, g: f32, resonance: f32, mode: u8) -> f32 {
        let res = resonance.clamp(0.0, 0.96);
        // Primary stage carries resonant peak (`k` down to `0.12`), stage 2 adds clean steep 24dB slope.
        let k1 = 2.0 - 1.88 * res;
        let k2 = 1.35 - 0.55 * res;

        let a1_1 = 1.0 / (1.0 + g * (g + k1));
        let a2_1 = g * a1_1;
        let a3_1 = g * a2_1;

        let v0 = flush_denormal(input);
        let v3_1 = v0 - self.s1_ic2;
        let v1_1 = a1_1 * self.s1_ic1 + a2_1 * v3_1;
        let v2_1 = self.s1_ic2 + a2_1 * self.s1_ic1 + a3_1 * v3_1;
        self.s1_ic1 = flush_denormal(2.0 * v1_1 - self.s1_ic1);
        self.s1_ic2 = flush_denormal(2.0 * v2_1 - self.s1_ic2);

        let stage1_out = match mode {
            1 => v1_1,
            2 => v0 - k1 * v1_1 - v2_1,
            _ => v2_1,
        };
        // Subtle analog saturation between the two 12dB poles tames extreme self-oscillation cleanly.
        let inter = (stage1_out * 0.85).tanh() * (1.0 / 0.85);

        let a1_2 = 1.0 / (1.0 + g * (g + k2));
        let a2_2 = g * a1_2;
        let a3_2 = g * a2_2;

        let v3_2 = inter - self.s2_ic2;
        let v1_2 = a1_2 * self.s2_ic1 + a2_2 * v3_2;
        let v2_2 = self.s2_ic2 + a2_2 * self.s2_ic1 + a3_2 * v3_2;
        self.s2_ic1 = flush_denormal(2.0 * v1_2 - self.s2_ic1);
        self.s2_ic2 = flush_denormal(2.0 * v2_2 - self.s2_ic2);

        let out = match mode {
            1 => v1_2,
            2 => inter - k2 * v1_2 - v2_2,
            _ => v2_2,
        };
        sanitize_rt(out)
    }
}

// ---------------------------------------------------------------------------
// Zero-Allocation 2x Polyphase Half-Band Allpass Oversampler (`TapeSaturator`)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Default)]
struct AllpassStage {
    x1: f32,
    y1: f32,
}

impl AllpassStage {
    #[inline]
    fn process(&mut self, x: f32, a: f32) -> f32 {
        let y = flush_denormal(a * (x - self.y1) + self.x1);
        self.x1 = flush_denormal(x);
        self.y1 = y;
        y
    }
}

/// 6th-order 2-path polyphase allpass half-band filter (`> 68 dB` alias rejection, stack-only).
#[derive(Copy, Clone, Debug, Default)]
pub struct HalfBandChannel2x {
    up_a: [AllpassStage; 2],
    up_b: [AllpassStage; 2],
    dn_a: [AllpassStage; 2],
    dn_b: [AllpassStage; 2],
    dn_prev_b: f32,
}

impl HalfBandChannel2x {
    // HIIR-style 4-coefficient steep half-band polyphase allpass constants.
    const A0: f32 = 0.079_866_43;
    const A1: f32 = 0.545_353_65;
    const B0: f32 = 0.283_829_33;
    const B1: f32 = 0.834_411_86;

    #[inline]
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Upsamples `input` (`1x -> 2x`) producing two oversampled points `(s0, s1)`.
    #[inline]
    #[must_use]
    pub fn upsample(&mut self, input: f32) -> (f32, f32) {
        let x = flush_denormal(input);
        let a0 = self.up_a[0].process(x, Self::A0);
        let y0 = self.up_a[1].process(a0, Self::A1);
        let b0 = self.up_b[0].process(x, Self::B0);
        let y1 = self.up_b[1].process(b0, Self::B1);
        (y0, y1)
    }

    /// Downsamples two `2x`-rate points `(s0, s1)` back to `1x` with anti-aliasing rejection.
    #[inline]
    #[must_use]
    pub fn downsample(&mut self, s0: f32, s1: f32) -> f32 {
        let da0 = self.dn_a[0].process(flush_denormal(s0), Self::A0);
        let a_out = self.dn_a[1].process(da0, Self::A1);
        let db0 = self.dn_b[0].process(flush_denormal(s1), Self::B0);
        let b_cur = self.dn_b[1].process(db0, Self::B1);
        let out = 0.5 * (a_out + self.dn_prev_b);
        self.dn_prev_b = b_cur;
        sanitize_rt(out)
    }
}

// ---------------------------------------------------------------------------
// Band-Limited PolyBLEP Oscillator Helpers & Deterministic Pink/White Noise
// ---------------------------------------------------------------------------

#[inline]
#[must_use]
pub fn poly_blep(t: f32, dt: f32) -> f32 {
    if dt <= 1.0e-7 {
        return 0.0;
    }
    if t < dt {
        let u = t / dt;
        u + u - u * u - 1.0
    } else if t > 1.0 - dt {
        let u = (t - 1.0) / dt;
        u * u + u + u + 1.0
    } else {
        0.0
    }
}

/// Band-limited PolyBLEP sawtooth in `-1.0..=1.0` for `phase` in `0.0..1.0` and increment `dt`.
#[inline]
#[must_use]
pub fn osc_polyblep_saw(phase: f32, dt: f32) -> f32 {
    let naive = 2.0 * phase - 1.0;
    naive - poly_blep(phase, dt)
}

/// Band-limited PolyBLEP variable-width pulse in `-1.0..=1.0` (`pw` in `0.05..=0.95`).
#[inline]
#[must_use]
pub fn osc_polyblep_pulse(phase: f32, dt: f32, pw: f32) -> f32 {
    let width = pw.clamp(0.05, 0.95);
    let mut val = if phase < width { 1.0 } else { -1.0 };
    val += poly_blep(phase, dt);
    let shifted = (phase - width + 1.0).fract();
    val -= poly_blep(shifted, dt);
    val
}

/// Smooth low-alias triangle wave in `-1.0..=1.0`.
#[inline]
#[must_use]
pub fn osc_triangle(phase: f32) -> f32 {
    if phase < 0.25 {
        4.0 * phase
    } else if phase < 0.75 {
        2.0 - 4.0 * phase
    } else {
        4.0 * phase - 4.0
    }
}

/// Band-limited morphing multi-harmonic wavetable oscillator (`morph` in `0.0..=1.0`).
#[inline]
#[must_use]
pub fn osc_wavetable(phase: f32, dt: f32, morph: f32) -> f32 {
    let p = core::f32::consts::TAU * phase;
    let m = morph.clamp(0.0, 1.0);
    let mut sum = p.sin() * (0.72 - 0.20 * m);
    if dt * 2.0 < 0.46 {
        sum += (2.0 * p).sin() * (0.18 + 0.22 * m);
    }
    if dt * 3.0 < 0.46 {
        sum += (3.0 * p).sin() * (0.10 + 0.26 * m);
    }
    if dt * 5.0 < 0.46 {
        sum += (5.0 * p).sin() * (0.20 * m);
    }
    if dt * 7.0 < 0.46 {
        sum += (7.0 * p).sin() * (0.12 * m);
    }
    sum
}

/// Zero-syscall deterministic white + Paul Kellet pink noise generator.
#[derive(Copy, Clone, Debug)]
pub struct RtNoiseGen {
    seed: u32,
    b0: f32,
    b1: f32,
    b2: f32,
}

impl Default for RtNoiseGen {
    fn default() -> Self {
        Self::new(0x6D2B_79F5)
    }
}

impl RtNoiseGen {
    #[must_use]
    pub const fn new(seed: u32) -> Self {
        Self {
            seed: if seed == 0 { 0x6D2B_79F5 } else { seed },
            b0: 0.0,
            b1: 0.0,
            b2: 0.0,
        }
    }

    /// Generates a warm pink/white noise blend in `-1.0..=1.0`.
    #[inline]
    pub fn next_pink_white(&mut self) -> f32 {
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.seed = if x == 0 { 0x6D2B_79F5 } else { x };
        let white = ((x >> 8) as f32) * (1.0 / 8_388_608.0) - 1.0;

        self.b0 = flush_denormal(0.99765 * self.b0 + white * 0.0990460);
        self.b1 = flush_denormal(0.96300 * self.b1 + white * 0.2965164);
        self.b2 = flush_denormal(0.57000 * self.b2 + white * 1.0526913);
        let pink = (self.b0 + self.b1 + self.b2 + white * 0.1848) * 0.22;
        (0.65 * pink + 0.35 * white).clamp(-1.0, 1.0)
    }
}

// ---------------------------------------------------------------------------
// Real-Time ADSR Envelope (`IsorKeys` & `IsorPoly`)
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum AdsrStage {
    #[default]
    Idle,
    Attack,
    Hold,
    Decay,
    Sustain,
    Release,
}

#[derive(Copy, Clone, Debug, Default)]
pub struct RtAdsr {
    pub stage: AdsrStage,
    pub level: f32,
    pub hold_remaining: u32,
    release_step: f32,
}

impl RtAdsr {
    pub const IDLE: Self = Self {
        stage: AdsrStage::Idle,
        level: 0.0,
        hold_remaining: 0,
        release_step: 0.001,
    };

    #[inline]
    #[must_use]
    pub const fn with_level(level: f32) -> Self {
        Self {
            stage: AdsrStage::Idle,
            level,
            hold_remaining: 0,
            release_step: 0.001,
        }
    }

    #[inline]
    #[must_use]
    pub const fn is_active(&self) -> bool {
        !matches!(self.stage, AdsrStage::Idle)
    }

    #[inline]
    pub fn trigger(&mut self, hold_samples: u32) {
        self.stage = AdsrStage::Attack;
        self.hold_remaining = hold_samples;
    }

    #[inline]
    pub fn release(&mut self, release_samples: f32) {
        if self.is_active() && !matches!(self.stage, AdsrStage::Release) {
            self.stage = AdsrStage::Release;
            let start = self.level.max(1.0e-4);
            self.release_step = start / release_samples.max(1.0);
        }
    }

    #[inline]
    pub fn fast_panic_release(&mut self, sample_rate: f32) {
        if self.is_active() {
            self.stage = AdsrStage::Release;
            let panic_samples = (0.004 * sample_rate).max(8.0);
            self.release_step = self.level.max(1.0e-3) / panic_samples;
        }
    }

    #[inline]
    #[must_use]
    pub fn tick(&mut self, attack_inc: f32, decay_dec: f32, sustain_level: f32) -> f32 {
        match self.stage {
            AdsrStage::Idle => 0.0,
            AdsrStage::Attack => {
                self.level += attack_inc;
                if self.level >= 1.0 {
                    self.level = 1.0;
                    self.stage = if self.hold_remaining > 0 {
                        AdsrStage::Hold
                    } else {
                        AdsrStage::Decay
                    };
                }
                self.level
            }
            AdsrStage::Hold => {
                if self.hold_remaining > 0 {
                    self.hold_remaining -= 1;
                }
                if self.hold_remaining == 0 {
                    self.stage = AdsrStage::Decay;
                }
                1.0
            }
            AdsrStage::Decay => {
                self.level -= decay_dec;
                if self.level <= sustain_level {
                    self.level = sustain_level;
                    if sustain_level <= 1.0e-5 {
                        self.level = 0.0;
                        self.stage = AdsrStage::Idle;
                    } else {
                        self.stage = AdsrStage::Sustain;
                    }
                }
                self.level
            }
            AdsrStage::Sustain => {
                self.level = sustain_level;
                self.level
            }
            AdsrStage::Release => {
                self.level -= self.release_step;
                if self.level <= 0.0 {
                    self.level = 0.0;
                    self.stage = AdsrStage::Idle;
                }
                self.level
            }
        }
    }
}
