//! ITU-R BS.1770-4 / EBU R128 K-weighted gated Integrated LUFS and 3.0 s Short-Term Max LUFS.

use std::f64::consts::PI;

use isor_core::{MAX_SAMPLE_RATE, MIN_SAMPLE_RATE};
use isor_protocol::OfflineRenderBuffer;
use serde::{Deserialize, Serialize};

/// Floor level in dBFS/LUFS returned for empty or completely silent audio buffers.
pub const SILENCE_FLOOR_DB: f32 = -120.0;

const MAX_REPORTED_DB: f64 = 48.0;
const ABSOLUTE_GATE_LUFS: f64 = -70.0;
const RELATIVE_GATE_OFFSET_LU: f64 = -10.0;
const INTEGRATED_BLOCK_HOPS: usize = 4; // 4 x 100 ms = 400 ms (75% overlap)
const SHORT_TERM_WINDOW_HOPS: usize = 30; // 30 x 100 ms = 3.0 s

/// EBU R128 / ITU-R BS.1770-4 stereo loudness measurement.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoudnessMeasurement {
    /// Gated integrated loudness over the analyzed buffer (`LUFS`, clamped to `[-120.0, 48.0]`).
    pub integrated_lufs: f32,
    /// Maximum 3.0 s sliding short-term loudness (`LUFS`, clamped to `[-120.0, 48.0]`).
    pub short_term_max_lufs: f32,
}

/// Second-order Direct Form II Transposed biquad filter evaluated in `f64`.
#[derive(Copy, Clone, Debug)]
struct BiquadF64 {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl BiquadF64 {
    const fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// ITU-R BS.1770-4 Stage 1 acoustic head-model high-shelf pre-filter.
    ///
    /// At `48_000 Hz`, reproduces ITU-R BS.1770-4 Table 1 coefficients to 14 decimal digits
    /// and warps accurately across `44_100`, `88_200`, `96_000` Hz and arbitrary valid rates.
    fn bs1770_stage1_pre_shelf(sample_rate: u32) -> Self {
        let fs = f64::from(sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE));
        let db = 3.999_843_853_973_347_f64;
        let f0 = 1_681.974_450_955_533_f64;
        let q = 0.707_175_236_955_419_6_f64;

        let k = (PI * (f0 / fs).min(0.45)).tan();
        let vh = 10.0_f64.powf(db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;

        let b0 = (vh + vb * k / q + k * k) / a0;
        let b1 = 2.0 * (k * k - vh) / a0;
        let b2 = (vh - vb * k / q + k * k) / a0;
        let a1 = 2.0 * (k * k - 1.0) / a0;
        let a2 = (1.0 - k / q + k * k) / a0;
        Self::new(b0, b1, b2, a1, a2)
    }

    /// ITU-R BS.1770-4 Stage 2 RLB (Revised Low-frequency B-curve) high-pass filter.
    ///
    /// At `48_000 Hz`, reproduces ITU-R BS.1770-4 Table 2 coefficients (`b = [1, -2, 1]`)
    /// to 14 decimal digits and warps accurately for `44_100`, `88_200`, `96_000` Hz and other rates.
    fn bs1770_stage2_rlb_highpass(sample_rate: u32) -> Self {
        let fs = f64::from(sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE));
        let f0 = 38.135_470_876_024_44_f64;
        let q = 0.500_327_037_323_877_3_f64;

        let k = (PI * (f0 / fs).min(0.45)).tan();
        let a0 = 1.0 + k / q + k * k;

        let b0 = 1.0;
        let b1 = -2.0;
        let b2 = 1.0;
        let a1 = 2.0 * (k * k - 1.0) / a0;
        let a2 = (1.0 - k / q + k * k) / a0;
        Self::new(b0, b1, b2, a1, a2)
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if y.is_finite() { y } else { 0.0 }
    }
}

#[inline]
pub(crate) fn sanitize_sample_f64(sample: f32) -> f64 {
    if sample.is_finite() {
        f64::from(sample)
    } else {
        0.0
    }
}

#[inline]
fn energy_to_lufs_f64(mean_sq_sum: f64) -> f64 {
    if !mean_sq_sum.is_finite() || mean_sq_sum <= 1.0e-12 {
        f64::from(SILENCE_FLOOR_DB)
    } else {
        (-0.691 + 10.0 * mean_sq_sum.log10()).clamp(f64::from(SILENCE_FLOOR_DB), MAX_REPORTED_DB)
    }
}

/// Computes ITU-R BS.1770-4 / EBU R128 gated Integrated LUFS and 3.0 s Short-Term Max LUFS.
///
/// - Sanitizes `NaN`/`Inf` samples to `0.0`.
/// - Returns `-120.0 LUFS` for empty or silent buffers.
/// - Uses 400 ms sliding gating blocks with 100 ms hop (75% overlap), `-70.0 LUFS` absolute gate,
///   and `-10.0 LU` relative gate.
/// - Falls back gracefully to ungated mean energy for buffers shorter than `400 ms` (integrated)
///   or `3.0 s` (short-term max).
#[must_use]
pub fn measure_ebu_r128_lufs(buf: &OfflineRenderBuffer) -> LoudnessMeasurement {
    let n = buf.frame_len();
    if n == 0
        || (buf.left[..n].iter().all(|&s| s == 0.0) && buf.right[..n].iter().all(|&s| s == 0.0))
    {
        return LoudnessMeasurement {
            integrated_lufs: SILENCE_FLOOR_DB,
            short_term_max_lufs: SILENCE_FLOOR_DB,
        };
    }

    let sr = buf.sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE);
    let mut pre_l = BiquadF64::bs1770_stage1_pre_shelf(sr);
    let mut rlb_l = BiquadF64::bs1770_stage2_rlb_highpass(sr);
    let mut pre_r = BiquadF64::bs1770_stage1_pre_shelf(sr);
    let mut rlb_r = BiquadF64::bs1770_stage2_rlb_highpass(sr);

    // 100 ms hop step (`sr / 10` frames; exact for 44.1 / 48 / 88.2 / 96 kHz).
    let hop_frames = ((sr as usize) / 10).max(1);
    let complete_hop_cap = n / hop_frames;
    let mut complete_hop_energies: Vec<f64> = Vec::with_capacity(complete_hop_cap);

    let mut total_energy = 0.0_f64;
    let mut hop_energy = 0.0_f64;
    let mut hop_count = 0_usize;

    for (&raw_l, &raw_r) in buf.left[..n].iter().zip(&buf.right[..n]) {
        let l = sanitize_sample_f64(raw_l);
        let r = sanitize_sample_f64(raw_r);
        let kl = rlb_l.process(pre_l.process(l));
        let kr = rlb_r.process(pre_r.process(r));
        // Stereo BS.1770-4 channel weighting: G_L = 1.0, G_R = 1.0.
        let e = kl * kl + kr * kr;
        total_energy += e;
        hop_energy += e;
        hop_count += 1;
        if hop_count == hop_frames {
            complete_hop_energies.push(hop_energy);
            hop_energy = 0.0;
            hop_count = 0;
        }
    }

    let full_window_lufs = energy_to_lufs_f64(total_energy / (n as f64));

    // Integrated LUFS: 400 ms (4 hops) sliding blocks with absolute (-70 LUFS) and relative (-10 LU) gates.
    let integrated_lufs = if complete_hop_energies.len() < INTEGRATED_BLOCK_HOPS {
        full_window_lufs
    } else {
        let block_frames = (hop_frames * INTEGRATED_BLOCK_HOPS) as f64;
        let mut abs_gated_means =
            Vec::with_capacity(complete_hop_energies.len() - INTEGRATED_BLOCK_HOPS + 1);
        for win in complete_hop_energies.windows(INTEGRATED_BLOCK_HOPS) {
            let sum_e: f64 = win.iter().copied().sum();
            let mean_z = sum_e / block_frames;
            if energy_to_lufs_f64(mean_z) > ABSOLUTE_GATE_LUFS {
                abs_gated_means.push(mean_z);
            }
        }

        if abs_gated_means.is_empty() {
            f64::from(SILENCE_FLOOR_DB)
        } else {
            let abs_mean =
                abs_gated_means.iter().copied().sum::<f64>() / (abs_gated_means.len() as f64);
            let rel_threshold = energy_to_lufs_f64(abs_mean) + RELATIVE_GATE_OFFSET_LU;

            let mut rel_sum = 0.0_f64;
            let mut rel_count = 0_usize;
            for &z in &abs_gated_means {
                if energy_to_lufs_f64(z) > rel_threshold {
                    rel_sum += z;
                    rel_count += 1;
                }
            }

            if rel_count == 0 {
                energy_to_lufs_f64(abs_mean)
            } else {
                energy_to_lufs_f64(rel_sum / (rel_count as f64))
            }
        }
    };

    // Short-term max LUFS: 3.0 s (30 hops) sliding window.
    let short_term_max_lufs = if complete_hop_energies.len() < SHORT_TERM_WINDOW_HOPS {
        full_window_lufs
    } else {
        let window_frames = (hop_frames * SHORT_TERM_WINDOW_HOPS) as f64;
        let mut max_st = f64::from(SILENCE_FLOOR_DB);
        for win in complete_hop_energies.windows(SHORT_TERM_WINDOW_HOPS) {
            let sum_e: f64 = win.iter().copied().sum();
            let st = energy_to_lufs_f64(sum_e / window_frames);
            if st > max_st {
                max_st = st;
            }
        }
        max_st
    };

    LoudnessMeasurement {
        integrated_lufs: integrated_lufs as f32,
        short_term_max_lufs: short_term_max_lufs as f32,
    }
}
