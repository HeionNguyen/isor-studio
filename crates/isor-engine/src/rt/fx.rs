//! Real-time 5-FX Core Rack processors (`ParametricEq4`, `SidechainComp`, `TapeSaturator`, `ChorusDelay`, `LushReverb`)
//! and mixer strip sidechain ducker (`0` heap allocations, `0` locks, `NaN`/`Inf`-immune).

use core::f32::consts::TAU;
use crate::dsp_tables::{ChorusDelayBuffers, FDN_BRANCH_COUNT, LushReverbBuffers};
use crate::rt::dsp::{
    HalfBandChannel2x, StereoZdfSvf, SvfResponse, flush_denormal, rt_db_to_linear, sanitize_rt,
};
use isor_protocol::DelaySyncDivision;

// ---------------------------------------------------------------------------
// 1. ParametricEq4 (`core.fx.eq4`)
// ---------------------------------------------------------------------------

/// Validated scalar parameters for [`ParametricEq4`].
#[derive(Copy, Clone, Debug)]
pub struct ParametricEq4Params {
    pub hp_hz: f32,
    pub hp_q: f32,
    pub low_freq_hz: f32,
    pub low_gain_db: f32,
    pub mid1_freq_hz: f32,
    pub mid1_gain_db: f32,
    pub mid1_q: f32,
    pub mid2_freq_hz: f32,
    pub mid2_gain_db: f32,
    pub mid2_q: f32,
    pub high_freq_hz: f32,
    pub high_gain_db: f32,
    pub output_db: f32,
}

/// 4-band + High-Pass cascaded ZDF SVF stereo Parametric EQ.
#[derive(Clone, Debug)]
pub struct ParametricEq4 {
    params: ParametricEq4Params,
    sample_rate: f32,
    hp: StereoZdfSvf,
    low_shelf: StereoZdfSvf,
    mid1_bell: StereoZdfSvf,
    mid2_bell: StereoZdfSvf,
    high_shelf: StereoZdfSvf,
    output_gain: f32,
}

impl ParametricEq4 {
    #[must_use]
    pub fn new(sample_rate: u32, params: ParametricEq4Params) -> Self {
        let mut eq = Self {
            params,
            sample_rate: (sample_rate.max(1)) as f32,
            hp: StereoZdfSvf::passthrough(),
            low_shelf: StereoZdfSvf::passthrough(),
            mid1_bell: StereoZdfSvf::passthrough(),
            mid2_bell: StereoZdfSvf::passthrough(),
            high_shelf: StereoZdfSvf::passthrough(),
            output_gain: 1.0,
        };
        eq.recompute_coeffs();
        eq
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.hp.reset();
        self.low_shelf.reset();
        self.mid1_bell.reset();
        self.mid2_bell.reset();
        self.high_shelf.reset();
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        self.hp
            .set_coeffs(SvfResponse::HighPass, sr, p.hp_hz, p.hp_q, 0.0);
        self.low_shelf.set_coeffs(
            SvfResponse::LowShelf,
            sr,
            p.low_freq_hz,
            0.707_106_77,
            p.low_gain_db,
        );
        self.mid1_bell.set_coeffs(
            SvfResponse::PeakingBell,
            sr,
            p.mid1_freq_hz,
            p.mid1_q,
            p.mid1_gain_db,
        );
        self.mid2_bell.set_coeffs(
            SvfResponse::PeakingBell,
            sr,
            p.mid2_freq_hz,
            p.mid2_q,
            p.mid2_gain_db,
        );
        self.high_shelf.set_coeffs(
            SvfResponse::HighShelf,
            sr,
            p.high_freq_hz,
            0.707_106_77,
            p.high_gain_db,
        );
        self.output_gain = rt_db_to_linear(p.output_db.clamp(-36.0, 24.0));
    }

    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        let g = self.output_gain;
        for i in 0..n {
            let (l, r) = self.hp.tick_stereo(left[i], right[i]);
            let (l, r) = self.low_shelf.tick_stereo(l, r);
            let (l, r) = self.mid1_bell.tick_stereo(l, r);
            let (l, r) = self.mid2_bell.tick_stereo(l, r);
            let (l, r) = self.high_shelf.tick_stereo(l, r);
            left[i] = sanitize_rt(l * g);
            right[i] = sanitize_rt(r * g);
        }
    }
}

// ---------------------------------------------------------------------------
// 2. SidechainComp (`core.fx.comp`)
// ---------------------------------------------------------------------------

/// Validated scalar parameters for [`SidechainComp`].
#[derive(Copy, Clone, Debug)]
pub struct SidechainCompParams {
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub knee_db: f32,
    pub makeup_db: f32,
    pub mix: f32,
    pub use_sidechain: f32,
}

/// Stereo Peak/RMS soft-knee compressor supporting internal or external sidechain key routing.
#[derive(Clone, Debug)]
pub struct SidechainComp {
    params: SidechainCompParams,
    sample_rate: f32,
    threshold_db: f32,
    slope: f32,
    knee_db: f32,
    attack_coeff: f32,
    release_coeff: f32,
    makeup_db: f32,
    mix: f32,
    use_external_sc: bool,
    env_gr_db: f32,
}

impl SidechainComp {
    #[must_use]
    pub fn new(sample_rate: u32, params: SidechainCompParams) -> Self {
        let mut comp = Self {
            params,
            sample_rate: (sample_rate.max(1)) as f32,
            threshold_db: -18.0,
            slope: 0.75,
            knee_db: 6.0,
            attack_coeff: 0.99,
            release_coeff: 0.999,
            makeup_db: 0.0,
            mix: 1.0,
            use_external_sc: true,
            env_gr_db: 0.0,
        };
        comp.recompute_coeffs();
        comp
    }

    #[inline]
    #[must_use]
    pub const fn wants_external_sidechain(&self) -> bool {
        self.use_external_sc
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.env_gr_db = 0.0;
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        self.threshold_db = if p.threshold_db.is_finite() {
            p.threshold_db.clamp(-80.0, 12.0)
        } else {
            -18.0
        };
        let ratio = if p.ratio.is_finite() {
            p.ratio.clamp(1.0, 40.0)
        } else {
            4.0
        };
        self.slope = (1.0 - 1.0 / ratio).clamp(0.0, 0.98);
        self.knee_db = if p.knee_db.is_finite() {
            p.knee_db.clamp(0.0, 36.0)
        } else {
            6.0
        };
        let atk_s = (if p.attack_ms.is_finite() {
            p.attack_ms.clamp(0.05, 500.0)
        } else {
            10.0
        }) * 0.001;
        let rel_s = (if p.release_ms.is_finite() {
            p.release_ms.clamp(2.0, 5_000.0)
        } else {
            140.0
        }) * 0.001;

        self.attack_coeff = (-1.0 / (atk_s * sr).max(1.0)).exp().clamp(0.0, 0.999_99);
        self.release_coeff = (-1.0 / (rel_s * sr).max(1.0)).exp().clamp(0.0, 0.999_995);
        self.makeup_db = if p.makeup_db.is_finite() {
            p.makeup_db.clamp(-24.0, 24.0)
        } else {
            0.0
        };
        self.mix = if p.mix.is_finite() {
            p.mix.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.use_external_sc = p.use_sidechain.is_finite() && p.use_sidechain >= 0.5;
    }

    pub fn process_stereo(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        ext_key: Option<(&[f32], &[f32])>,
    ) {
        let n = left.len().min(right.len());
        let use_ext = self.use_external_sc
            && ext_key.is_some_and(|(kl, kr)| kl.len() >= n && kr.len() >= n);
        let dry_mix = 1.0 - self.mix;
        let wet_mix = self.mix;

        for i in 0..n {
            let in_l = sanitize_rt(left[i]);
            let in_r = sanitize_rt(right[i]);
            let (kl, kr) = if use_ext && let Some((ek_l, ek_r)) = ext_key {
                (sanitize_rt(ek_l[i]), sanitize_rt(ek_r[i]))
            } else {
                (in_l, in_r)
            };

            let rms_like = (0.5 * (kl * kl + kr * kr)).sqrt();
            let peak_like = kl.abs().max(kr.abs());
            let det = (0.65 * peak_like + 0.35 * rms_like).max(1.0e-5);
            let det_db = 20.0 * det.log10();

            let over = det_db - self.threshold_db;
            let target_gr_db = if self.knee_db <= 1.0e-4 {
                if over > 0.0 { over * self.slope } else { 0.0 }
            } else if 2.0 * over <= -self.knee_db {
                0.0
            } else if 2.0 * over >= self.knee_db {
                over * self.slope
            } else {
                let x = over + 0.5 * self.knee_db;
                self.slope * (x * x) / (2.0 * self.knee_db)
            };

            let coeff = if target_gr_db > self.env_gr_db {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            self.env_gr_db = flush_denormal(coeff * self.env_gr_db + (1.0 - coeff) * target_gr_db);

            let wet_gain = rt_db_to_linear(self.makeup_db - self.env_gr_db);
            left[i] = sanitize_rt(in_l * dry_mix + (in_l * wet_gain) * wet_mix);
            right[i] = sanitize_rt(in_r * dry_mix + (in_r * wet_gain) * wet_mix);
        }
    }
}

// ---------------------------------------------------------------------------
// 3. TapeSaturator (`core.fx.sat`) — Mandatory 2x Oversampling
// ---------------------------------------------------------------------------

/// Validated scalar parameters for [`TapeSaturator`].
#[derive(Copy, Clone, Debug)]
pub struct TapeSaturatorParams {
    pub drive: f32,
    pub asymmetry: f32,
    pub tone: f32,
    pub output_db: f32,
    pub mix: f32,
}

/// 2x-oversampled asymmetric tape/tube saturator with DC blocker and tilt tone EQ.
#[derive(Clone, Debug)]
pub struct TapeSaturator {
    params: TapeSaturatorParams,
    sample_rate: f32,
    hb_l: HalfBandChannel2x,
    hb_r: HalfBandChannel2x,
    tilt_low: StereoZdfSvf,
    tilt_high: StereoZdfSvf,
    dc_prev_in_l: f32,
    dc_prev_out_l: f32,
    dc_prev_in_r: f32,
    dc_prev_out_r: f32,
    dc_pole: f32,
    drive_gain: f32,
    inv_norm: f32,
    bias: f32,
    bias_tanh: f32,
    output_gain: f32,
    mix: f32,
}

impl TapeSaturator {
    #[must_use]
    pub fn new(sample_rate: u32, params: TapeSaturatorParams) -> Self {
        let mut sat = Self {
            params,
            sample_rate: (sample_rate.max(1)) as f32,
            hb_l: HalfBandChannel2x::default(),
            hb_r: HalfBandChannel2x::default(),
            tilt_low: StereoZdfSvf::passthrough(),
            tilt_high: StereoZdfSvf::passthrough(),
            dc_prev_in_l: 0.0,
            dc_prev_out_l: 0.0,
            dc_prev_in_r: 0.0,
            dc_prev_out_r: 0.0,
            dc_pole: 0.998,
            drive_gain: 1.5,
            inv_norm: 1.0,
            bias: 0.0,
            bias_tanh: 0.0,
            output_gain: 1.0,
            mix: 0.6,
        };
        sat.recompute_coeffs();
        sat
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.hb_l.reset();
        self.hb_r.reset();
        self.tilt_low.reset();
        self.tilt_high.reset();
        self.dc_prev_in_l = 0.0;
        self.dc_prev_out_l = 0.0;
        self.dc_prev_in_r = 0.0;
        self.dc_prev_out_r = 0.0;
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        let drive = if p.drive.is_finite() {
            p.drive.clamp(0.0, 1.0)
        } else {
            0.22
        };
        let asym = if p.asymmetry.is_finite() {
            p.asymmetry.clamp(-1.0, 1.0)
        } else {
            0.15
        };
        let tone = if p.tone.is_finite() {
            p.tone.clamp(-1.0, 1.0)
        } else {
            0.0
        };

        // Smooth musical tape/tube pre-gain (`1.0` -> `11.0`, ~0..+20.8 dB).
        self.drive_gain = 1.0 + drive * 10.0;
        self.bias = asym * 0.34 * (0.20 + 0.80 * drive);
        self.bias_tanh = self.bias.tanh();
        let ref_peak = ((self.drive_gain + self.bias).tanh() - self.bias_tanh).abs();
        self.inv_norm = 1.0 / ref_peak.max(0.45);

        // Tilt EQ pivoted around 900 Hz (`tone > 0` boosts highs & cuts lows; `tone < 0` warms lows & rolls highs).
        let tilt_db = tone * 6.5;
        self.tilt_low
            .set_coeffs(SvfResponse::LowShelf, sr, 420.0, 0.707_106_77, -tilt_db);
        self.tilt_high
            .set_coeffs(SvfResponse::HighShelf, sr, 1_850.0, 0.707_106_77, tilt_db);

        self.dc_pole = (1.0 - (TAU * 16.0 / sr)).clamp(0.95, 0.999_8);
        self.output_gain = rt_db_to_linear(
            if p.output_db.is_finite() {
                p.output_db.clamp(-36.0, 24.0)
            } else {
                0.0
            },
        );
        self.mix = if p.mix.is_finite() {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.6
        };
    }

    #[inline]
    fn shape_sample(&self, x: f32) -> f32 {
        let driven = x * self.drive_gain + self.bias;
        (driven.tanh() - self.bias_tanh) * self.inv_norm
    }

    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        let dry_w = 1.0 - self.mix;
        let wet_w = self.mix * self.output_gain;

        for i in 0..n {
            let dry_l = sanitize_rt(left[i]);
            let dry_r = sanitize_rt(right[i]);

            // 1. 2x Upsample -> Non-linear asymmetric waveshaper -> 2x Anti-aliasing Downsample
            let (u0_l, u1_l) = self.hb_l.upsample(dry_l);
            let s0_l = self.shape_sample(u0_l);
            let s1_l = self.shape_sample(u1_l);
            let raw_wet_l = self.hb_l.downsample(s0_l, s1_l);

            let (u0_r, u1_r) = self.hb_r.upsample(dry_r);
            let s0_r = self.shape_sample(u0_r);
            let s1_r = self.shape_sample(u1_r);
            let raw_wet_r = self.hb_r.downsample(s0_r, s1_r);

            // 2. DC blocker so asymmetric waveshaping never accumulates DC offset
            let dc_l = flush_denormal(
                raw_wet_l - self.dc_prev_in_l + self.dc_pole * self.dc_prev_out_l,
            );
            self.dc_prev_in_l = raw_wet_l;
            self.dc_prev_out_l = dc_l;

            let dc_r = flush_denormal(
                raw_wet_r - self.dc_prev_in_r + self.dc_pole * self.dc_prev_out_r,
            );
            self.dc_prev_in_r = raw_wet_r;
            self.dc_prev_out_r = dc_r;

            // 3. Tilt Tone shaping + parallel dry/wet blend
            let (t_l, t_r) = self.tilt_low.tick_stereo(dc_l, dc_r);
            let (wet_l, wet_r) = self.tilt_high.tick_stereo(t_l, t_r);

            left[i] = sanitize_rt(dry_l * dry_w + wet_l * wet_w);
            right[i] = sanitize_rt(dry_r * dry_w + wet_r * wet_w);
        }
    }
}

// ---------------------------------------------------------------------------
// 4. ChorusDelay (`core.fx.mod_delay`)
// ---------------------------------------------------------------------------

/// Validated scalar parameters for [`ChorusDelay`].
#[derive(Copy, Clone, Debug)]
pub struct ChorusDelayParams {
    pub note_div: f64,
    pub feedback: f32,
    pub feedback_cut_hz: f32,
    pub chorus_rate_hz: f32,
    pub chorus_depth: f32,
    pub ping_pong: f32,
    pub mix: f32,
}

/// Stereo quadrature modulated chorus + BPM-synced Ping-Pong Delay with pre-allocated delay memory.
#[derive(Clone, Debug)]
pub struct ChorusDelay {
    params: ChorusDelayParams,
    buffers: ChorusDelayBuffers,
    sample_rate: f32,
    bpm: f64,
    chorus_write: usize,
    delay_write: usize,
    lfo_phase: f32,
    lfo_inc: f32,
    chorus_base_samples: f32,
    chorus_mod_samples: f32,
    target_delay_samples: f32,
    current_delay_samples: f32,
    feedback: f32,
    fb_lp_coeff: f32,
    fb_lp_state_l: f32,
    fb_lp_state_r: f32,
    ping_pong: f32,
    mix: f32,
}

impl ChorusDelay {
    #[must_use]
    pub fn new(
        sample_rate: u32,
        bpm: f64,
        params: ChorusDelayParams,
        buffers: ChorusDelayBuffers,
    ) -> Self {
        let mut cd = Self {
            params,
            buffers,
            sample_rate: (sample_rate.max(1)) as f32,
            bpm: if bpm.is_finite() {
                bpm.clamp(1.0, 999.0)
            } else {
                120.0
            },
            chorus_write: 0,
            delay_write: 0,
            lfo_phase: 0.0,
            lfo_inc: 0.0,
            chorus_base_samples: 320.0,
            chorus_mod_samples: 80.0,
            target_delay_samples: 18_000.0,
            current_delay_samples: 18_000.0,
            feedback: 0.35,
            fb_lp_coeff: 0.5,
            fb_lp_state_l: 0.0,
            fb_lp_state_r: 0.0,
            ping_pong: 1.0,
            mix: 0.25,
        };
        cd.recompute_coeffs(true);
        cd
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs(true);
    }

    pub fn set_bpm(&mut self, bpm: f64) {
        if bpm.is_finite() {
            self.bpm = bpm.clamp(1.0, 999.0);
            self.recompute_coeffs(false);
        }
    }

    pub fn reset(&mut self) {
        self.buffers.chorus_l.fill(0.0);
        self.buffers.chorus_r.fill(0.0);
        self.buffers.delay_l.fill(0.0);
        self.buffers.delay_r.fill(0.0);
        self.chorus_write = 0;
        self.delay_write = 0;
        self.fb_lp_state_l = 0.0;
        self.fb_lp_state_r = 0.0;
    }

    fn recompute_coeffs(&mut self, snap_delay: bool) {
        let sr = self.sample_rate;
        let p = self.params;
        let div = DelaySyncDivision::from_param_value(p.note_div);
        let safe_bpm = self.bpm.clamp(20.0, 999.0);
        let delay_sec = (60.0 / safe_bpm) * div.beats();
        let max_delay = (self.buffers.delay_l.len().saturating_sub(8)).max(16) as f32;
        self.target_delay_samples = ((delay_sec as f32) * sr).clamp(16.0, max_delay);
        if snap_delay {
            self.current_delay_samples = self.target_delay_samples;
        }

        let rate = if p.chorus_rate_hz.is_finite() {
            p.chorus_rate_hz.clamp(0.02, 12.0)
        } else {
            0.85
        };
        let depth = if p.chorus_depth.is_finite() {
            p.chorus_depth.clamp(0.0, 1.0)
        } else {
            0.35
        };
        self.lfo_inc = (rate / sr).clamp(0.0, 0.25);

        let max_chorus = (self.buffers.chorus_l.len().saturating_sub(8)).max(16) as f32;
        self.chorus_base_samples = (0.0085 * sr).clamp(8.0, max_chorus * 0.5);
        self.chorus_mod_samples = (0.0055 * depth * sr).clamp(0.0, max_chorus * 0.4);

        self.feedback = if p.feedback.is_finite() {
            p.feedback.clamp(0.0, 0.96)
        } else {
            0.35
        };
        let cut_hz = if p.feedback_cut_hz.is_finite() {
            p.feedback_cut_hz.clamp(120.0, 0.44 * sr)
        } else {
            4_500.0_f32.min(0.44 * sr)
        };
        self.fb_lp_coeff = (-TAU * cut_hz / sr).exp().clamp(0.0, 0.995);
        self.ping_pong = if p.ping_pong.is_finite() {
            p.ping_pong.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.mix = if p.mix.is_finite() {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.25
        };
    }

    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        let c_len = self.buffers.chorus_l.len().min(self.buffers.chorus_r.len());
        let d_len = self.buffers.delay_l.len().min(self.buffers.delay_r.len());
        if c_len < 16 || d_len < 16 {
            return;
        }

        let dry_w = 1.0 - self.mix;
        let wet_w = self.mix;
        let pp = self.ping_pong;

        for i in 0..n {
            let in_l = sanitize_rt(left[i]);
            let in_r = sanitize_rt(right[i]);

            // 1. Stereo quadrature modulated chorus
            self.buffers.chorus_l[self.chorus_write] = in_l;
            self.buffers.chorus_r[self.chorus_write] = in_r;

            let ang = TAU * self.lfo_phase;
            self.lfo_phase += self.lfo_inc;
            if self.lfo_phase >= 1.0 {
                self.lfo_phase -= 1.0;
            }

            let tap_c_l = self.chorus_base_samples + self.chorus_mod_samples * ang.sin();
            let tap_c_r = self.chorus_base_samples + self.chorus_mod_samples * ang.cos();
            let chor_l = read_ring_linear(&self.buffers.chorus_l[..c_len], self.chorus_write, tap_c_l);
            let chor_r = read_ring_linear(&self.buffers.chorus_r[..c_len], self.chorus_write, tap_c_r);

            self.chorus_write += 1;
            if self.chorus_write >= c_len {
                self.chorus_write = 0;
            }

            // 2. Smoothly slewed BPM-synced Ping-Pong Delay
            self.current_delay_samples +=
                0.002 * (self.target_delay_samples - self.current_delay_samples);
            let d_tap = self.current_delay_samples;
            let del_l = read_ring_linear(&self.buffers.delay_l[..d_len], self.delay_write, d_tap);
            let del_r = read_ring_linear(&self.buffers.delay_r[..d_len], self.delay_write, d_tap);

            // Low-pass damp feedback path (`feedback_cut_hz`)
            let c_lp = self.fb_lp_coeff;
            self.fb_lp_state_l = flush_denormal((1.0 - c_lp) * del_l + c_lp * self.fb_lp_state_l);
            self.fb_lp_state_r = flush_denormal((1.0 - c_lp) * del_r + c_lp * self.fb_lp_state_r);

            // Ping-pong cross-coupling (`pp == 1.0`: mono sum feeds L -> R -> L; `pp == 0.0`: straight stereo)
            let mono_in = 0.5 * (chor_l + chor_r);
            let feed_in_l = chor_l * (1.0 - pp) + mono_in * pp;
            let feed_in_r = chor_r * (1.0 - pp);

            let fb_from_l = self.fb_lp_state_l * (1.0 - pp) + self.fb_lp_state_r * pp;
            let fb_from_r = self.fb_lp_state_r * (1.0 - pp) + self.fb_lp_state_l * pp;

            self.buffers.delay_l[self.delay_write] =
                flush_denormal((feed_in_l + fb_from_l * self.feedback).tanh());
            self.buffers.delay_r[self.delay_write] =
                flush_denormal((feed_in_r + fb_from_r * self.feedback).tanh());

            self.delay_write += 1;
            if self.delay_write >= d_len {
                self.delay_write = 0;
            }

            let wet_l = 0.45 * chor_l + 0.75 * del_l;
            let wet_r = 0.45 * chor_r + 0.75 * del_r;
            left[i] = sanitize_rt(in_l * dry_w + wet_l * wet_w);
            right[i] = sanitize_rt(in_r * dry_w + wet_r * wet_w);
        }
    }
}

#[inline]
#[must_use]
fn read_ring_linear(buf: &[f32], write_idx: usize, delay_samples: f32) -> f32 {
    let len = buf.len();
    if len < 4 {
        return 0.0;
    }
    let clamped = delay_samples.clamp(1.0, (len - 3) as f32);
    let whole = clamped as usize;
    let frac = clamped - (whole as f32);
    let idx0 = (write_idx + len - whole) % len;
    let idx1 = (idx0 + len - 1) % len;
    buf[idx0] + (buf[idx1] - buf[idx0]) * frac
}

// ---------------------------------------------------------------------------
// 5. LushReverb (`core.fx.reverb`) — 8-Branch Hadamard FDN (`FDN-8`)
// ---------------------------------------------------------------------------

/// Validated scalar parameters for [`LushReverb`].
#[derive(Copy, Clone, Debug)]
pub struct LushReverbParams {
    pub pre_delay_ms: f32,
    pub size: f32,
    pub decay: f32,
    pub damping: f32,
    pub width: f32,
    pub mix: f32,
}

/// 8-branch orthogonal Walsh-Hadamard Feedback Delay Network stereo reverb.
#[derive(Clone, Debug)]
pub struct LushReverb {
    params: LushReverbParams,
    buffers: LushReverbBuffers,
    sample_rate: f32,
    predelay_write: usize,
    predelay_samples: usize,
    branch_writes: [usize; FDN_BRANCH_COUNT],
    branch_lengths: [usize; FDN_BRANCH_COUNT],
    branch_gains: [f32; FDN_BRANCH_COUNT],
    damp_states: [f32; FDN_BRANCH_COUNT],
    damp_coeff: f32,
    width: f32,
    mix: f32,
}

impl LushReverb {
    /// Mutually-incommensurate base branch delays in milliseconds (scaled by `size`).
    const BASE_BRANCH_MS: [f32; FDN_BRANCH_COUNT] = [
        19.31, 23.87, 28.73, 34.19, 39.71, 46.37, 53.93, 61.79,
    ];

    #[must_use]
    pub fn new(sample_rate: u32, params: LushReverbParams, buffers: LushReverbBuffers) -> Self {
        let mut rev = Self {
            params,
            buffers,
            sample_rate: (sample_rate.max(1)) as f32,
            predelay_write: 0,
            predelay_samples: 1,
            branch_writes: [0; FDN_BRANCH_COUNT],
            branch_lengths: [256; FDN_BRANCH_COUNT],
            branch_gains: [0.8; FDN_BRANCH_COUNT],
            damp_states: [0.0; FDN_BRANCH_COUNT],
            damp_coeff: 0.5,
            width: 1.0,
            mix: 0.22,
        };
        rev.recompute_coeffs();
        rev
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.buffers.predelay_l.fill(0.0);
        self.buffers.predelay_r.fill(0.0);
        for b in &mut self.buffers.branches {
            b.fill(0.0);
        }
        self.predelay_write = 0;
        self.branch_writes = [0; FDN_BRANCH_COUNT];
        self.damp_states = [0.0; FDN_BRANCH_COUNT];
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let p = self.params;
        let pre_ms = if p.pre_delay_ms.is_finite() {
            p.pre_delay_ms.clamp(0.0, 250.0)
        } else {
            18.0
        };
        let max_pre = self.buffers.predelay_l.len().saturating_sub(2).max(1);
        self.predelay_samples = (((pre_ms * 0.001) * sr) as usize).clamp(1, max_pre);

        let size = if p.size.is_finite() {
            p.size.clamp(0.0, 1.0)
        } else {
            0.55
        };
        let decay_s = if p.decay.is_finite() {
            p.decay.clamp(0.08, 25.0)
        } else {
            1.8
        };
        let damping = if p.damping.is_finite() {
            p.damping.clamp(0.0, 1.0)
        } else {
            0.65
        };

        let size_scale = 0.42 + 0.88 * size;
        for idx in 0..FDN_BRANCH_COUNT {
            let max_b = self.buffers.branches[idx].len().saturating_sub(4).max(32);
            let branch_sec = (Self::BASE_BRANCH_MS[idx] * size_scale) * 0.001;
            let len = ((branch_sec * sr).round() as usize).clamp(32, max_b);
            self.branch_lengths[idx] = len;
            self.branch_writes[idx] %= len;

            let actual_sec = (len as f32) / sr;
            let rt60_gain = 10.0_f32.powf(-3.0 * actual_sec / decay_s);
            self.branch_gains[idx] = rt60_gain.clamp(0.0, 0.985);
        }

        self.damp_coeff = (0.08 + 0.80 * damping).clamp(0.0, 0.92);
        self.width = if p.width.is_finite() {
            p.width.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.mix = if p.mix.is_finite() {
            p.mix.clamp(0.0, 1.0)
        } else {
            0.22
        };
    }

    pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len());
        let pre_len = self
            .buffers
            .predelay_l
            .len()
            .min(self.buffers.predelay_r.len());
        if pre_len < 4 {
            return;
        }

        let dry_w = 1.0 - self.mix;
        let wet_w = self.mix;
        let damp_c = self.damp_coeff;
        let one_minus_damp = 1.0 - damp_c;

        for i in 0..n {
            let dry_l = sanitize_rt(left[i]);
            let dry_r = sanitize_rt(right[i]);

            // 1. Pre-delay ring buffer
            self.buffers.predelay_l[self.predelay_write] = dry_l;
            self.buffers.predelay_r[self.predelay_write] = dry_r;
            let pre_read = (self.predelay_write + pre_len - self.predelay_samples) % pre_len;
            let pre_l = self.buffers.predelay_l[pre_read];
            let pre_r = self.buffers.predelay_r[pre_read];
            self.predelay_write += 1;
            if self.predelay_write >= pre_len {
                self.predelay_write = 0;
            }

            // 2. Read & damp all 8 FDN delay branches
            let mut y = [0.0_f32; FDN_BRANCH_COUNT];
            for b in 0..FDN_BRANCH_COUNT {
                let w_pos = self.branch_writes[b];
                let raw_out = self.buffers.branches[b][w_pos];
                let damped =
                    flush_denormal(one_minus_damp * raw_out + damp_c * self.damp_states[b]);
                self.damp_states[b] = damped;
                y[b] = damped * self.branch_gains[b];
            }

            // 3. Orthogonal 8x8 normalized Walsh-Hadamard mixing (`1 / sqrt(8) == 0.35355339`)
            let mixed = hadamard8_normalized(y);

            // 4. Inject stereo pre-delayed signal with decorrelated branch polarities
            let inj = [
                pre_l * 0.25,
                pre_r * 0.25,
                pre_l * 0.25,
                -pre_r * 0.25,
                -pre_l * 0.25,
                pre_r * 0.25,
                pre_l * 0.25,
                pre_r * 0.25,
            ];
            for b in 0..FDN_BRANCH_COUNT {
                let len = self.branch_lengths[b];
                let w_pos = self.branch_writes[b];
                self.buffers.branches[b][w_pos] = flush_denormal(mixed[b] + inj[b]);
                let next_pos = w_pos + 1;
                self.branch_writes[b] = if next_pos >= len { 0 } else { next_pos };
            }

            // 5. Decorrelated stereo output tap + Mid/Side stereo width control
            let raw_wet_l = (y[0] - y[2] + y[4] - y[6]) * 0.55;
            let raw_wet_r = (y[1] - y[3] + y[5] - y[7]) * 0.55;
            let mid = 0.5 * (raw_wet_l + raw_wet_r);
            let side = 0.5 * (raw_wet_l - raw_wet_r) * self.width;
            let wet_l = mid + side;
            let wet_r = mid - side;

            left[i] = sanitize_rt(dry_l * dry_w + wet_l * wet_w);
            right[i] = sanitize_rt(dry_r * dry_w + wet_r * wet_w);
        }
    }
}

#[inline]
#[must_use]
fn hadamard8_normalized(x: [f32; 8]) -> [f32; 8] {
    // Stage 1
    let a0 = x[0] + x[1];
    let a1 = x[0] - x[1];
    let a2 = x[2] + x[3];
    let a3 = x[2] - x[3];
    let a4 = x[4] + x[5];
    let a5 = x[4] - x[5];
    let a6 = x[6] + x[7];
    let a7 = x[6] - x[7];
    // Stage 2
    let b0 = a0 + a2;
    let b1 = a1 + a3;
    let b2 = a0 - a2;
    let b3 = a1 - a3;
    let b4 = a4 + a6;
    let b5 = a5 + a7;
    let b6 = a4 - a6;
    let b7 = a5 - a7;
    // Stage 3 * (1 / sqrt(8))
    const NORM: f32 = 0.353_553_38;
    [
        (b0 + b4) * NORM,
        (b1 + b5) * NORM,
        (b2 + b6) * NORM,
        (b3 + b7) * NORM,
        (b0 - b4) * NORM,
        (b1 - b5) * NORM,
        (b2 - b6) * NORM,
        (b3 - b7) * NORM,
    ]
}

// ---------------------------------------------------------------------------
// Strip Sidechain Ducker (`TrackSnapshot::sidechain` fallback when not consumed by `SidechainComp`)
// ---------------------------------------------------------------------------

/// Mixer strip external sidechain ducker honoring `SidechainRoute { amount_db, release_ms }`.
#[derive(Copy, Clone, Debug)]
pub struct StripSidechainDucker {
    sample_rate: f32,
    amount_db: f32,
    release_ms: f32,
    attack_coeff: f32,
    release_coeff: f32,
    env: f32,
}

impl StripSidechainDucker {
    #[must_use]
    pub fn new(sample_rate: u32, amount_db: f32, release_ms: f32) -> Self {
        let mut d = Self {
            sample_rate: (sample_rate.max(1)) as f32,
            amount_db,
            release_ms,
            attack_coeff: 0.95,
            release_coeff: 0.999,
            env: 0.0,
        };
        d.recompute_coeffs();
        d
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = (sample_rate.max(1)) as f32;
        if (self.sample_rate - sr).abs() <= f32::EPSILON {
            return;
        }
        self.sample_rate = sr;
        self.recompute_coeffs();
    }

    pub fn reset(&mut self) {
        self.env = 0.0;
    }

    fn recompute_coeffs(&mut self) {
        let sr = self.sample_rate;
        let atk_s = 0.002_f32;
        let rel_s = (if self.release_ms.is_finite() {
            self.release_ms.clamp(1.0, 5_000.0)
        } else {
            140.0
        }) * 0.001;
        self.attack_coeff = (-1.0 / (atk_s * sr).max(1.0)).exp().clamp(0.0, 0.999_9);
        self.release_coeff = (-1.0 / (rel_s * sr).max(1.0)).exp().clamp(0.0, 0.999_995);
    }

    pub fn process_stereo(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        key_l: &[f32],
        key_r: &[f32],
    ) {
        let n = left.len().min(right.len()).min(key_l.len()).min(key_r.len());
        let max_mod_db = if self.amount_db.is_finite() {
            self.amount_db.clamp(-60.0, 24.0)
        } else {
            -4.5
        };

        for i in 0..n {
            let kl = sanitize_rt(key_l[i]).abs();
            let kr = sanitize_rt(key_r[i]).abs();
            let key_level = (kl.max(kr) * 2.4).clamp(0.0, 1.0);
            let coeff = if key_level > self.env {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            self.env = flush_denormal(coeff * self.env + (1.0 - coeff) * key_level);
            let gain = rt_db_to_linear(max_mod_db * self.env);
            left[i] = sanitize_rt(left[i] * gain);
            right[i] = sanitize_rt(right[i] * gain);
        }
    }
}

// ---------------------------------------------------------------------------
// Unified Polymorphic RT FX Chain Slot (`0` vtable / `0` dynamic allocation)
// ---------------------------------------------------------------------------

/// Zero-allocation tagged union of built-in Core FX and external plugin placeholder.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum RtFxProcessor {
    Eq4(ParametricEq4),
    Comp(SidechainComp),
    Sat(TapeSaturator),
    ModDelay(ChorusDelay),
    Reverb(LushReverb),
    ExternalPassthrough,
}

impl RtFxProcessor {
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        match self {
            Self::Eq4(fx) => fx.set_sample_rate(sample_rate),
            Self::Comp(fx) => fx.set_sample_rate(sample_rate),
            Self::Sat(fx) => fx.set_sample_rate(sample_rate),
            Self::ModDelay(fx) => fx.set_sample_rate(sample_rate),
            Self::Reverb(fx) => fx.set_sample_rate(sample_rate),
            Self::ExternalPassthrough => {}
        }
    }

    pub fn set_bpm(&mut self, bpm: f64) {
        if let Self::ModDelay(fx) = self {
            fx.set_bpm(bpm);
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Eq4(fx) => fx.reset(),
            Self::Comp(fx) => fx.reset(),
            Self::Sat(fx) => fx.reset(),
            Self::ModDelay(fx) => fx.reset(),
            Self::Reverb(fx) => fx.reset(),
            Self::ExternalPassthrough => {}
        }
    }

    #[must_use]
    pub const fn consumes_external_sidechain(&self) -> bool {
        match self {
            Self::Comp(comp) => comp.wants_external_sidechain(),
            _ => false,
        }
    }

    pub fn process_stereo(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        ext_key: Option<(&[f32], &[f32])>,
    ) {
        match self {
            Self::Eq4(fx) => fx.process_stereo(left, right),
            Self::Comp(fx) => fx.process_stereo(left, right, ext_key),
            Self::Sat(fx) => fx.process_stereo(left, right),
            Self::ModDelay(fx) => fx.process_stereo(left, right),
            Self::Reverb(fx) => fx.process_stereo(left, right),
            Self::ExternalPassthrough => {}
        }
    }
}
