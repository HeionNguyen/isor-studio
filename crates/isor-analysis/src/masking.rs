//! Pure-Rust iterative Cooley-Tukey Radix-2 STFT/FFT low-end spectral masking detector
//! (`40..=160 Hz`) for audible non-bus track pairs.

use std::f64::consts::{FRAC_1_SQRT_2, PI};
use std::sync::Arc;

use isor_core::{BarBeat, MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, TempoMap, TrackId};
use isor_protocol::{
    LOW_END_MASKING_MAX_HZ, LOW_END_MASKING_MIN_HZ, LowEndMaskingAlert, OfflineRenderBuffer,
    TrackKind, TrackSnapshot,
};

use crate::error::AnalysisError;
use crate::lufs::{SILENCE_FLOOR_DB, sanitize_sample_f64};
use crate::true_peak::linear_to_dbfs_f64;

/// Maximum frequency bin spacing (`Hz/bin`) used to choose a power-of-2 STFT window length.
const MAX_BIN_RESOLUTION_HZ: f64 = 12.0;
const MIN_FFT_SIZE: usize = 1024;
const MAX_FFT_SIZE: usize = 32_768;

/// Tracks already high-passed at or above this cutoff are considered carved out of the sub/low band.
const CARVED_HPF_THRESHOLD_HZ: f32 = 110.0;
/// Active ducking sidechain threshold (`amount_db <= -1.0 dB`) that mitigates low-end collisions.
const ACTIVE_SIDECHAIN_DUCK_DB: f32 = -1.0;

/// Minimum per-bin RMS magnitude (`dBFS`) required on both tracks in the same low-end bin to flag a clash.
const BIN_MASKING_THRESHOLD_DBFS: f32 = -36.0;
/// Maximum allowed level disparity (`dB`) between two tracks in the same bin to count as mutual masking.
const BIN_MASKING_MAX_DIFF_DB: f32 = 18.0;

/// Allocation-frugal iterative Cooley-Tukey Radix-2 FFT workspace with precomputed bit-reversal
/// indices and periodic Hann window.
struct Radix2StftWorkspace {
    fft_size: usize,
    bit_rev: Vec<usize>,
    hann_window: Vec<f64>,
    hann_rms_scale: f64,
    re: Vec<f64>,
    im: Vec<f64>,
}

impl Radix2StftWorkspace {
    fn new(fft_size: usize) -> Self {
        let size = fft_size
            .next_power_of_two()
            .clamp(MIN_FFT_SIZE, MAX_FFT_SIZE);
        let bits = size.trailing_zeros();

        let mut bit_rev = vec![0_usize; size];
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            *slot = i.reverse_bits() >> (usize::BITS - bits);
        }

        let mut hann_window = Vec::with_capacity(size);
        let mut window_sum = 0.0_f64;
        let denom = size as f64;
        for k in 0..size {
            let w = 0.5 * (1.0 - (2.0 * PI * (k as f64) / denom).cos());
            window_sum += w;
            hann_window.push(w);
        }
        // One-sided sine RMS normalization: amplitude scale `2.0 / sum(w)` times `1 / sqrt(2)`.
        let hann_rms_scale = (2.0 / window_sum.max(1.0)) * FRAC_1_SQRT_2;

        Self {
            fft_size: size,
            bit_rev,
            hann_window,
            hann_rms_scale,
            re: vec![0.0_f64; size],
            im: vec![0.0_f64; size],
        }
    }

    /// Runs an in-place iterative Cooley-Tukey Radix-2 FFT over `self.re` and `self.im`.
    fn fft_in_place(&mut self) {
        let n = self.fft_size;
        for i in 0..n {
            let j = self.bit_rev[i];
            if i < j {
                self.re.swap(i, j);
                self.im.swap(i, j);
            }
        }

        let mut len = 2_usize;
        while len <= n {
            let half = len >> 1;
            let angle = -2.0 * PI / (len as f64);
            let wlen_re = angle.cos();
            let wlen_im = angle.sin();

            let mut start = 0_usize;
            while start < n {
                let mut w_re = 1.0_f64;
                let mut w_im = 0.0_f64;
                for k in 0..half {
                    let i0 = start + k;
                    let i1 = i0 + half;
                    let u_re = self.re[i0];
                    let u_im = self.im[i0];
                    let v_re = self.re[i1] * w_re - self.im[i1] * w_im;
                    let v_im = self.re[i1] * w_im + self.im[i1] * w_re;

                    self.re[i0] = u_re + v_re;
                    self.im[i0] = u_im + v_im;
                    self.re[i1] = u_re - v_re;
                    self.im[i1] = u_im - v_im;

                    let next_w_re = w_re * wlen_re - w_im * wlen_im;
                    w_im = w_re * wlen_im + w_im * wlen_re;
                    w_re = next_w_re;
                }
                start += len;
            }
            len <<= 1;
        }
    }

    /// Computes per-bin RMS magnitude across `bin_range` for one bar slice `bar_range`
    /// using 50% hop Hann-windowed STFT frames (with safe zero-padding for short/partial bars).
    fn analyze_bar_bins(
        &mut self,
        left: &[f32],
        right: &[f32],
        bar_range: std::ops::Range<usize>,
        bin_range: std::ops::RangeInclusive<usize>,
        out_bin_rms: &mut Vec<f64>,
    ) {
        let bar_lo = bar_range.start;
        let bar_hi = bar_range.end;
        let store_bin_lo = *bin_range.start();
        let store_bin_hi = *bin_range.end();
        let bin_count = store_bin_hi.saturating_sub(store_bin_lo) + 1;
        out_bin_rms.clear();
        out_bin_rms.resize(bin_count, 0.0);

        let bar_len = bar_hi.saturating_sub(bar_lo);
        if bar_len == 0 {
            return;
        }

        let n = self.fft_size;
        let mut frame_count = 0_usize;

        if bar_len < n {
            // Apply a Hann window sized to the active short bar and zero-pad the remainder so
            // short bars are not attenuated by the leading taper of a much larger window.
            let mut active_wsum = 0.0_f64;
            let bar_len_f = bar_len as f64;
            for k in 0..bar_len {
                let w = if bar_len == 1 {
                    1.0
                } else {
                    0.5 * (1.0 - (2.0 * PI * (k as f64) / bar_len_f).cos())
                };
                active_wsum += w;
                let mid = 0.5
                    * (sanitize_sample_f64(left[bar_lo + k])
                        + sanitize_sample_f64(right[bar_lo + k]));
                self.re[k] = mid * w;
                self.im[k] = 0.0;
            }
            for k in bar_len..n {
                self.re[k] = 0.0;
                self.im[k] = 0.0;
            }
            self.fft_in_place();
            let scale = (2.0 / active_wsum.max(1.0)) * FRAC_1_SQRT_2;
            let scale_sq = scale * scale;
            for (slot, bin) in out_bin_rms.iter_mut().zip(store_bin_lo..=store_bin_hi) {
                let mag_sq = (self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin]) * scale_sq;
                *slot += mag_sq;
            }
            frame_count = 1;
        } else {
            let hop = (n / 2).max(1);
            let scale_sq = self.hann_rms_scale * self.hann_rms_scale;
            let mut pos = bar_lo;
            let mut last_frame_start = bar_lo;

            while pos + n <= bar_hi {
                for k in 0..n {
                    let mid = 0.5
                        * (sanitize_sample_f64(left[pos + k])
                            + sanitize_sample_f64(right[pos + k]));
                    self.re[k] = mid * self.hann_window[k];
                    self.im[k] = 0.0;
                }
                self.fft_in_place();
                for (slot, bin) in out_bin_rms.iter_mut().zip(store_bin_lo..=store_bin_hi) {
                    let mag_sq =
                        (self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin]) * scale_sq;
                    *slot += mag_sq;
                }
                frame_count += 1;
                last_frame_start = pos;
                pos += hop;
            }

            // Cover trailing samples at the end of the bar with one aligned final window if missed.
            let tail_start = bar_hi - n;
            if tail_start > last_frame_start {
                for k in 0..n {
                    let mid = 0.5
                        * (sanitize_sample_f64(left[tail_start + k])
                            + sanitize_sample_f64(right[tail_start + k]));
                    self.re[k] = mid * self.hann_window[k];
                    self.im[k] = 0.0;
                }
                self.fft_in_place();
                for (slot, bin) in out_bin_rms.iter_mut().zip(store_bin_lo..=store_bin_hi) {
                    let mag_sq =
                        (self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin]) * scale_sq;
                    *slot += mag_sq;
                }
                frame_count += 1;
            }
        }

        if frame_count > 0 {
            let inv_frames = 1.0 / (frame_count as f64);
            for slot in out_bin_rms.iter_mut() {
                *slot = (*slot * inv_frames).sqrt();
            }
        }
    }
}

#[must_use]
fn choose_fft_size(sample_rate: u32) -> usize {
    let min_bins = (f64::from(sample_rate) / MAX_BIN_RESOLUTION_HZ).ceil() as usize;
    min_bins
        .next_power_of_two()
        .clamp(MIN_FFT_SIZE, MAX_FFT_SIZE)
}

/// Refines a peak FFT bin index into a sub-bin frequency estimate via quadratic log-magnitude
/// interpolation across `(k - 1, k, k + 1)`, clamped to `[LOW_END_MASKING_MIN_HZ, LOW_END_MASKING_MAX_HZ]`.
fn estimate_peak_hz_parabolic(
    bin_idx: usize,
    store_bin_lo: usize,
    mags_a: &[f64],
    mags_b: &[f64],
    df: f64,
) -> f32 {
    let rel = bin_idx.saturating_sub(store_bin_lo);
    let delta = if rel > 0 && rel + 1 < mags_a.len() && rel + 1 < mags_b.len() {
        let m_prev = mags_a[rel - 1].min(mags_b[rel - 1]);
        let m_curr = mags_a[rel].min(mags_b[rel]);
        let m_next = mags_a[rel + 1].min(mags_b[rel + 1]);
        if m_prev > 1.0e-9 && m_curr > 1.0e-9 && m_next > 1.0e-9 {
            let a = m_prev.ln();
            let b = m_curr.ln();
            let c = m_next.ln();
            let denom = a - 2.0 * b + c;
            if denom.abs() > 1.0e-12 && denom < 0.0 {
                (0.5 * (a - c) / denom).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        } else {
            0.0
        }
    } else {
        0.0
    };

    let raw_hz = ((bin_idx as f64) + delta) * df;
    raw_hz.clamp(
        f64::from(LOW_END_MASKING_MIN_HZ),
        f64::from(LOW_END_MASKING_MAX_HZ),
    ) as f32
}

fn has_active_ducking_sidechain(a: &TrackSnapshot, b: &TrackSnapshot) -> bool {
    a.sidechain
        .as_ref()
        .is_some_and(|sc| sc.source_track_id == b.id && sc.amount_db <= ACTIVE_SIDECHAIN_DUCK_DB)
        || b.sidechain.as_ref().is_some_and(|sc| {
            sc.source_track_id == a.id && sc.amount_db <= ACTIVE_SIDECHAIN_DUCK_DB
        })
}

/// Detects per-bar FFT spectral low-end masking (`40..=160 Hz`) across all eligible audible
/// non-`TrackKind::Bus` track pairs.
///
/// - Skips muted tracks (and unsoloed tracks when any track is soloed), `TrackKind::Bus` tracks,
///   and tracks already carved with `hpf_hz >= 110.0`.
/// - Skips track pairs already mitigated by an active ducking sidechain (`amount_db <= -1.0 dB`)
///   in either direction.
/// - Returns validated [`LowEndMaskingAlert`] entries with `band_hz` inside `40..=160 Hz`,
///   parabolic-refined `peak_clash_hz`, `overlap_db`, clashing `bar_start..bar_end` span, and
///   an actionable HPF/sidechain remediation suggestion.
pub fn detect_fft_low_end_masking(
    tracks: &[Arc<TrackSnapshot>],
    stems: &[(TrackId, OfflineRenderBuffer)],
    tempo_map: &TempoMap,
    start_sample: u64,
    bar_start: u32,
    bar_end: u32,
) -> Result<Vec<LowEndMaskingAlert>, AnalysisError> {
    if bar_start == 0 || bar_end <= bar_start {
        return Err(AnalysisError::InvalidBarRange { bar_start, bar_end });
    }

    let sample_rate = tempo_map.sample_rate();
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
        return Err(AnalysisError::InvalidSampleRate(sample_rate));
    }

    for (_, stem_buf) in stems {
        if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&stem_buf.sample_rate) {
            return Err(AnalysisError::InvalidSampleRate(stem_buf.sample_rate));
        }
        if stem_buf.sample_rate != sample_rate {
            return Err(AnalysisError::SampleRateMismatch {
                expected: sample_rate,
                found: stem_buf.sample_rate,
            });
        }
        if stem_buf.left.len() != stem_buf.right.len() {
            return Err(AnalysisError::ChannelLengthMismatch {
                left: stem_buf.left.len(),
                right: stem_buf.right.len(),
            });
        }
    }

    let num_bars = usize::try_from(bar_end.saturating_sub(bar_start)).unwrap_or(0);
    if num_bars == 0 || stems.len() < 2 {
        return Ok(Vec::new());
    }

    // Precompute relative sample spans `[s0, s1)` for every bar in `bar_start..bar_end`.
    let mut bar_spans: Vec<(u32, usize, usize)> = Vec::with_capacity(num_bars);
    for bar in bar_start..bar_end {
        let b0 = tempo_map
            .bar_beat_to_sample(BarBeat::new(bar, 1, 0))?
            .as_u64()
            .saturating_sub(start_sample);
        let b1 = tempo_map
            .bar_beat_to_sample(BarBeat::new(bar.saturating_add(1), 1, 0))?
            .as_u64()
            .saturating_sub(start_sample);
        let s0 = usize::try_from(b0).unwrap_or(usize::MAX);
        let s1 = usize::try_from(b1).unwrap_or(usize::MAX);
        bar_spans.push((bar, s0, s1));
    }

    let fft_size = choose_fft_size(sample_rate);
    let df = f64::from(sample_rate) / (fft_size as f64);
    let nyquist_bin = fft_size / 2;

    // Bins strictly within `40..=160 Hz`.
    let bin_lo = ((f64::from(LOW_END_MASKING_MIN_HZ) / df).ceil() as usize).max(1);
    let bin_hi = ((f64::from(LOW_END_MASKING_MAX_HZ) / df).floor() as usize)
        .min(nyquist_bin.saturating_sub(1));
    if bin_lo > bin_hi {
        return Ok(Vec::new());
    }

    // Store one extra neighbor bin on each side for sub-bin parabolic frequency interpolation.
    let store_bin_lo = bin_lo.saturating_sub(1).max(1);
    let store_bin_hi = (bin_hi + 1).min(nyquist_bin.saturating_sub(1));
    let mut stft = Radix2StftWorkspace::new(fft_size);

    let any_solo = tracks.iter().any(|t| t.solo);

    struct TrackSpectralProfile<'a> {
        meta: &'a TrackSnapshot,
        /// Per-bar RMS linear magnitudes indexed by `bin - store_bin_lo`.
        per_bar_bin_rms: Vec<Vec<f64>>,
    }

    let mut profiles: Vec<TrackSpectralProfile<'_>> = Vec::new();
    let mut scratch_bins: Vec<f64> = Vec::with_capacity(store_bin_hi - store_bin_lo + 1);

    for (tid, stem_buf) in stems {
        let Some(meta) = tracks.iter().find(|t| t.id == *tid) else {
            continue;
        };
        if meta.kind == TrackKind::Bus {
            continue;
        }
        let audible = if any_solo { meta.solo } else { !meta.mute };
        if !audible {
            continue;
        }
        if meta.hpf_hz.is_some_and(|hz| hz >= CARVED_HPF_THRESHOLD_HZ) {
            continue;
        }

        let n = stem_buf.frame_len();
        if n == 0 {
            continue;
        }

        let mut per_bar_bin_rms = Vec::with_capacity(bar_spans.len());
        for &(_, s0, s1) in &bar_spans {
            let lo = s0.min(n);
            let hi = s1.min(n);
            stft.analyze_bar_bins(
                &stem_buf.left[..n],
                &stem_buf.right[..n],
                lo..hi,
                store_bin_lo..=store_bin_hi,
                &mut scratch_bins,
            );
            per_bar_bin_rms.push(scratch_bins.clone());
        }

        profiles.push(TrackSpectralProfile {
            meta: meta.as_ref(),
            per_bar_bin_rms,
        });
    }

    let mut alerts = Vec::new();
    for i in 0..profiles.len() {
        for j in (i + 1)..profiles.len() {
            let a = &profiles[i];
            let b = &profiles[j];

            if has_active_ducking_sidechain(a.meta, b.meta) {
                continue;
            }

            let mut first_clash_bar: Option<u32> = None;
            let mut last_clash_bar: u32 = bar_start;
            let mut best_overlap_db = SILENCE_FLOOR_DB;
            let mut best_peak_hz: Option<f32> = None;
            let mut min_clash_bin: Option<usize> = None;
            let mut max_clash_bin: Option<usize> = None;

            for (bar_idx, &(bar_num, _, _)) in bar_spans.iter().enumerate() {
                let mags_a = &a.per_bar_bin_rms[bar_idx];
                let mags_b = &b.per_bar_bin_rms[bar_idx];

                let mut bar_has_clash = false;
                for bin in bin_lo..=bin_hi {
                    let rel = bin - store_bin_lo;
                    let db_a = linear_to_dbfs_f64(mags_a[rel]);
                    let db_b = linear_to_dbfs_f64(mags_b[rel]);
                    if db_a >= BIN_MASKING_THRESHOLD_DBFS
                        && db_b >= BIN_MASKING_THRESHOLD_DBFS
                        && (db_a - db_b).abs() <= BIN_MASKING_MAX_DIFF_DB
                    {
                        bar_has_clash = true;
                        min_clash_bin = Some(min_clash_bin.map_or(bin, |m| m.min(bin)));
                        max_clash_bin = Some(max_clash_bin.map_or(bin, |m| m.max(bin)));

                        let overlap_db = db_a.min(db_b);
                        if best_peak_hz.is_none() || overlap_db > best_overlap_db {
                            best_overlap_db = overlap_db;
                            best_peak_hz = Some(estimate_peak_hz_parabolic(
                                bin,
                                store_bin_lo,
                                mags_a,
                                mags_b,
                                df,
                            ));
                        }
                    }
                }

                if bar_has_clash {
                    if first_clash_bar.is_none() {
                        first_clash_bar = Some(bar_num);
                    }
                    last_clash_bar = bar_num;
                }
            }

            if let (Some(clash_start), Some(peak_hz), Some(k_min), Some(k_max)) =
                (first_clash_bar, best_peak_hz, min_clash_bin, max_clash_bin)
            {
                let raw_lo = (((k_min as f64) - 0.5) * df)
                    .floor()
                    .min(f64::from(peak_hz.floor()))
                    .clamp(
                        f64::from(LOW_END_MASKING_MIN_HZ),
                        f64::from(LOW_END_MASKING_MAX_HZ - 1),
                    ) as u32;
                let raw_hi = (((k_max as f64) + 0.5) * df)
                    .ceil()
                    .max(f64::from(peak_hz.ceil()))
                    .clamp(f64::from(raw_lo + 1), f64::from(LOW_END_MASKING_MAX_HZ))
                    as u32;

                let target_for_hpf = if a.meta.is_percussion() && !b.meta.is_percussion() {
                    &b.meta.id
                } else if b.meta.is_percussion() && !a.meta.is_percussion() {
                    &a.meta.id
                } else {
                    &b.meta.id
                };
                let suggestion = format!(
                    "HPF @ 120Hz or sidechain ducking on {target_for_hpf} (~{peak_hz:.0}Hz clash)"
                );

                let alert = LowEndMaskingAlert::new(
                    a.meta.id.clone(),
                    b.meta.id.clone(),
                    (raw_lo, raw_hi),
                    clash_start,
                    last_clash_bar.saturating_add(1),
                    suggestion,
                )?
                .with_spectral_details(Some(peak_hz), Some(best_overlap_db))?;

                alerts.push(alert);
            }
        }
    }

    Ok(alerts)
}
