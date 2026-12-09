//! Offline bounce & deterministic acoustic metrics (`analysis.bounce_metrics`) executed
//! strictly outside [`isor_session::SessionBackend`]'s state mutex.

use std::f64::consts::PI;
use std::sync::Arc;

use isor_core::{BarBeat, RevisionId, TempoMap, TrackId};
use isor_engine::graph::sanitize_sample;
use isor_engine::{OfflineBounce, compute_stereo_peak_rms};
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AnalysisBounceMetricsArgs, ExportBarRange, LowEndMaskingAlert,
    OfflineRenderBuffer, SessionViewSnapshot, TrackKind, TrackPeakMetric, TrackSnapshot,
    TransportMeta,
};
use isor_session::{SessionState, compute_export_window};

use crate::error::HarnessError;

const SILENCE_FLOOR_DB: f32 = -120.0;
const LOW_END_BAND_HZ: (u32, u32) = (45, 140);
const LOW_END_MASKING_THRESHOLD_DBFS: f32 = -34.0;
const LOW_END_MASKING_MAX_DIFF_DB: f32 = 16.0;

/// Second-order Direct Form II Transposed biquad filter evaluated in `f64` on offline bounce buffers.
#[derive(Copy, Clone, Debug)]
struct OfflineBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl OfflineBiquad {
    fn new(b0: f64, b1: f64, b2: f64, a1: f64, a2: f64) -> Self {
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

    /// ITU-R BS.1770-4 Stage 1 pre-filter (high-shelf `+3.99984385 dB` around `1681.97445 Hz`).
    fn bs1770_pre_shelf(sample_rate: u32) -> Self {
        let fs = f64::from(sample_rate.max(8_000));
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

    /// ITU-R BS.1770-4 Stage 2 RLB high-pass filter (`38.135470876 Hz`, `Q = 0.5003270373`).
    fn bs1770_rlb_highpass(sample_rate: u32) -> Self {
        let fs = f64::from(sample_rate.max(8_000));
        let f0 = 38.135_470_876_024_44_f64;
        let q = 0.500_327_037_323_877_3_f64;

        let k = (PI * (f0 / fs).min(0.45)).tan();
        let a0 = 1.0 + k / q + k * k;

        let b0 = 1.0 / a0;
        let b1 = -2.0 / a0;
        let b2 = 1.0 / a0;
        let a1 = 2.0 * (k * k - 1.0) / a0;
        let a2 = (1.0 - k / q + k * k) / a0;
        Self::new(b0, b1, b2, a1, a2)
    }

    /// 2nd-order Butterworth high-pass filter at `cutoff_hz`.
    fn butterworth_highpass(sample_rate: u32, cutoff_hz: f64) -> Self {
        let fs = f64::from(sample_rate.max(8_000));
        let k = (PI * (cutoff_hz / fs).clamp(1e-4, 0.45)).tan();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let a0 = 1.0 + k / q + k * k;
        Self::new(
            1.0 / a0,
            -2.0 / a0,
            1.0 / a0,
            2.0 * (k * k - 1.0) / a0,
            (1.0 - k / q + k * k) / a0,
        )
    }

    /// 2nd-order Butterworth low-pass filter at `cutoff_hz`.
    fn butterworth_lowpass(sample_rate: u32, cutoff_hz: f64) -> Self {
        let fs = f64::from(sample_rate.max(8_000));
        let k = (PI * (cutoff_hz / fs).clamp(1e-4, 0.45)).tan();
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let kk = k * k;
        let a0 = 1.0 + k / q + kk;
        Self::new(
            kk / a0,
            (2.0 * kk) / a0,
            kk / a0,
            2.0 * (kk - 1.0) / a0,
            (1.0 - k / q + kk) / a0,
        )
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        if y.is_finite() { y } else { 0.0 }
    }
}

/// Builds a stand-alone [`SessionViewSnapshot`] from an immutable [`SessionState`] so offline
/// bounces run completely outside `SessionBackend`'s `std::sync::Mutex`.
#[must_use]
pub fn build_bounce_view_snapshot(
    state: &SessionState,
    revision_id: RevisionId,
    has_pending_preview: bool,
) -> SessionViewSnapshot {
    SessionViewSnapshot {
        revision_id,
        active_ab_slot: if has_pending_preview {
            AbSlot::PreviewB
        } else {
            AbSlot::OriginalA
        },
        has_pending_preview,
        can_undo: false,
        can_redo: false,
        transport: TransportMeta {
            title: Arc::clone(state.title()),
            bpm: state.bpm(),
            time_signature: state.time_signature(),
            ppq: state.ppq(),
            scale: state.scale(),
            is_playing: true,
            loop_range: state.default_loop_range(),
        },
        master: state.master(),
        sections: Arc::clone(state.sections()),
        chords: Arc::clone(state.chords()),
        tracks: Arc::clone(state.tracks()),
        pending_diff: None,
    }
}

#[inline]
fn linear_to_dbfs(val: f32) -> f32 {
    if !val.is_finite() || val <= 1.0e-6 {
        SILENCE_FLOOR_DB
    } else {
        (20.0 * val.log10()).clamp(SILENCE_FLOOR_DB, 48.0)
    }
}

#[inline]
fn energy_to_lufs(mean_sq_sum: f64) -> f32 {
    if !mean_sq_sum.is_finite() || mean_sq_sum <= 1.0e-12 {
        SILENCE_FLOOR_DB
    } else {
        (-0.691 + 10.0 * mean_sq_sum.log10()).clamp(f64::from(SILENCE_FLOOR_DB), 48.0) as f32
    }
}

/// Evaluates 4x oversampled Catmull-Rom cubic interpolation true-peak and digital full-scale clips.
fn measure_true_peak_and_clipping(buf: &OfflineRenderBuffer) -> (f32, u64) {
    let n = buf.left.len().min(buf.right.len());
    if n == 0 {
        return (SILENCE_FLOOR_DB, 0);
    }

    let mut max_tp: f32 = 0.0;
    let mut clipped: u64 = 0;

    for ch_samples in [&buf.left[..n], &buf.right[..n]] {
        for i in 0..n {
            let s1 = sanitize_sample(ch_samples[i]);
            let abs1 = s1.abs();
            if abs1 >= 1.0 {
                clipped = clipped.saturating_add(1);
            }
            if abs1 > max_tp {
                max_tp = abs1;
            }

            let s0 = if i > 0 {
                sanitize_sample(ch_samples[i - 1])
            } else {
                s1
            };
            let s2 = if i + 1 < n {
                sanitize_sample(ch_samples[i + 1])
            } else {
                s1
            };
            let s3 = if i + 2 < n {
                sanitize_sample(ch_samples[i + 2])
            } else {
                s2
            };

            let c0 = s1;
            let c1 = 0.5 * (s2 - s0);
            let c2 = s0 - 2.5 * s1 + 2.0 * s2 - 0.5 * s3;
            let c3 = 0.5 * (s3 - s0) + 1.5 * (s1 - s2);

            for &t in &[0.25_f32, 0.5_f32, 0.75_f32] {
                let interp = ((c3 * t + c2) * t + c1) * t + c0;
                let abs_interp = interp.abs();
                if abs_interp.is_finite() && abs_interp > max_tp {
                    max_tp = abs_interp;
                }
            }
        }
    }

    (linear_to_dbfs(max_tp), clipped)
}

/// Computes BS.1770-4 gated Integrated LUFS and maximum Short-Term (3.0 s) LUFS.
fn measure_bs1770_lufs(buf: &OfflineRenderBuffer) -> (f32, f32) {
    let n = buf.left.len().min(buf.right.len());
    if n == 0 {
        return (SILENCE_FLOOR_DB, SILENCE_FLOOR_DB);
    }

    let sr = buf.sample_rate.max(8_000);
    let mut pre_l = OfflineBiquad::bs1770_pre_shelf(sr);
    let mut rlb_l = OfflineBiquad::bs1770_rlb_highpass(sr);
    let mut pre_r = OfflineBiquad::bs1770_pre_shelf(sr);
    let mut rlb_r = OfflineBiquad::bs1770_rlb_highpass(sr);

    // Accumulate 100ms sub-block stereo K-weighted squared energies (`hop = sr / 10`).
    let hop_frames = ((sr as usize) / 10).max(1);
    let num_hops = n.div_ceil(hop_frames);
    let mut hop_energies: Vec<(f64, usize)> = Vec::with_capacity(num_hops);

    let mut total_energy = 0.0_f64;
    let mut chunk_energy = 0.0_f64;
    let mut chunk_count = 0_usize;

    for i in 0..n {
        let l = f64::from(sanitize_sample(buf.left[i]));
        let r = f64::from(sanitize_sample(buf.right[i]));
        let kl = rlb_l.process(pre_l.process(l));
        let kr = rlb_r.process(pre_r.process(r));
        let e = kl * kl + kr * kr;
        total_energy += e;
        chunk_energy += e;
        chunk_count += 1;
        if chunk_count == hop_frames {
            hop_energies.push((chunk_energy, chunk_count));
            chunk_energy = 0.0;
            chunk_count = 0;
        }
    }
    if chunk_count > 0 {
        hop_energies.push((chunk_energy, chunk_count));
    }

    let full_window_lufs = energy_to_lufs(total_energy / (n as f64));

    // Integrated LUFS over 400ms (4 hops) blocks with -70 LUFS absolute gate and -10 LU relative gate.
    let integrated_lufs = if hop_energies.len() < 4 {
        full_window_lufs
    } else {
        let mut block_means = Vec::with_capacity(hop_energies.len() - 3);
        for win in hop_energies.windows(4) {
            let sum_e: f64 = win.iter().map(|&(e, _)| e).sum();
            let sum_n: usize = win.iter().map(|&(_, c)| c).sum();
            if sum_n > 0 {
                let mean_z = sum_e / (sum_n as f64);
                if f64::from(energy_to_lufs(mean_z)) > -70.0 {
                    block_means.push(mean_z);
                }
            }
        }
        if block_means.is_empty() {
            SILENCE_FLOOR_DB
        } else {
            let abs_gated_mean = block_means.iter().sum::<f64>() / (block_means.len() as f64);
            let rel_gate_lufs = f64::from(energy_to_lufs(abs_gated_mean)) - 10.0;
            let rel_kept: Vec<f64> = block_means
                .into_iter()
                .filter(|&z| f64::from(energy_to_lufs(z)) > rel_gate_lufs)
                .collect();
            if rel_kept.is_empty() {
                energy_to_lufs(abs_gated_mean)
            } else {
                let final_mean = rel_kept.iter().sum::<f64>() / (rel_kept.len() as f64);
                energy_to_lufs(final_mean)
            }
        }
    };

    // Short-term max LUFS over 3.0s (30 hops) sliding windows.
    let short_term_max_lufs = if hop_energies.len() < 30 {
        full_window_lufs
    } else {
        let mut max_st = SILENCE_FLOOR_DB;
        for win in hop_energies.windows(30) {
            let sum_e: f64 = win.iter().map(|&(e, _)| e).sum();
            let sum_n: usize = win.iter().map(|&(_, c)| c).sum();
            if sum_n > 0 {
                let st = energy_to_lufs(sum_e / (sum_n as f64));
                if st > max_st {
                    max_st = st;
                }
            }
        }
        max_st
    };

    (integrated_lufs, short_term_max_lufs)
}

/// Detects overlapping `45..=140 Hz` low-end energy clashes across non-bus audible track pairs.
fn detect_low_end_masking(
    tracks: &[Arc<TrackSnapshot>],
    stems: &[(TrackId, OfflineRenderBuffer)],
    tempo_map: &TempoMap,
    start_sample: u64,
    bar_start: u32,
    bar_end: u32,
) -> Result<Vec<LowEndMaskingAlert>, HarnessError> {
    let any_solo = tracks.iter().any(|t| t.solo);
    let num_bars = usize::try_from(bar_end.saturating_sub(bar_start)).unwrap_or(0);
    if num_bars == 0 || stems.len() < 2 {
        return Ok(Vec::new());
    }

    // Precompute relative sample spans `[rel_start, rel_end)` for each bar in `bar_start..bar_end`.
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

    struct TrackLowBandProfile<'a> {
        meta: &'a TrackSnapshot,
        per_bar_db: Vec<f32>,
    }

    let mut profiles: Vec<TrackLowBandProfile<'_>> = Vec::new();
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
        // Tracks already high-passed at >= 110 Hz are intentionally carved out of the sub/low band.
        if meta.hpf_hz.is_some_and(|hz| hz >= 110.0) {
            continue;
        }

        let n = stem_buf.left.len().min(stem_buf.right.len());
        if n == 0 {
            continue;
        }

        let mut hp =
            OfflineBiquad::butterworth_highpass(stem_buf.sample_rate, f64::from(LOW_END_BAND_HZ.0));
        let mut lp =
            OfflineBiquad::butterworth_lowpass(stem_buf.sample_rate, f64::from(LOW_END_BAND_HZ.1));

        let mut band_sq: Vec<f32> = Vec::with_capacity(n);
        for i in 0..n {
            let mid = 0.5
                * (f64::from(sanitize_sample(stem_buf.left[i]))
                    + f64::from(sanitize_sample(stem_buf.right[i])));
            let filtered = lp.process(hp.process(mid)) as f32;
            band_sq.push(filtered * filtered);
        }

        let mut per_bar_db = Vec::with_capacity(bar_spans.len());
        for &(_, s0, s1) in &bar_spans {
            let lo = s0.min(n);
            let hi = s1.min(n);
            if hi <= lo {
                per_bar_db.push(SILENCE_FLOOR_DB);
            } else {
                let sum_sq: f64 = band_sq[lo..hi].iter().map(|&v| f64::from(v)).sum();
                let rms = (sum_sq / ((hi - lo) as f64)).sqrt() as f32;
                per_bar_db.push(linear_to_dbfs(rms));
            }
        }
        profiles.push(TrackLowBandProfile {
            meta: meta.as_ref(),
            per_bar_db,
        });
    }

    let mut alerts = Vec::new();
    for i in 0..profiles.len() {
        for j in (i + 1)..profiles.len() {
            let a = &profiles[i];
            let b = &profiles[j];

            // Active ducking sidechain between the pair already mitigates low-end collision.
            let linked_sidechain = a
                .meta
                .sidechain
                .as_ref()
                .is_some_and(|sc| sc.source_track_id == b.meta.id && sc.amount_db <= -1.0)
                || b.meta
                    .sidechain
                    .as_ref()
                    .is_some_and(|sc| sc.source_track_id == a.meta.id && sc.amount_db <= -1.0);
            if linked_sidechain {
                continue;
            }

            let mut first_clash_bar: Option<u32> = None;
            let mut last_clash_bar: u32 = bar_start;
            for (bar_idx, &(bar_num, _, _)) in bar_spans.iter().enumerate() {
                let db_a = a.per_bar_db[bar_idx];
                let db_b = b.per_bar_db[bar_idx];
                if db_a >= LOW_END_MASKING_THRESHOLD_DBFS
                    && db_b >= LOW_END_MASKING_THRESHOLD_DBFS
                    && (db_a - db_b).abs() <= LOW_END_MASKING_MAX_DIFF_DB
                {
                    if first_clash_bar.is_none() {
                        first_clash_bar = Some(bar_num);
                    }
                    last_clash_bar = bar_num;
                }
            }

            if let Some(clash_start) = first_clash_bar {
                let target_for_hpf = if a.meta.is_percussion() && !b.meta.is_percussion() {
                    &b.meta.id
                } else if b.meta.is_percussion() && !a.meta.is_percussion() {
                    &a.meta.id
                } else {
                    &b.meta.id
                };
                let suggestion =
                    format!("suggest HPF @ 120Hz or sidechain ducking on {target_for_hpf}");
                alerts.push(LowEndMaskingAlert::new(
                    a.meta.id.clone(),
                    b.meta.id.clone(),
                    LOW_END_BAND_HZ,
                    clash_start,
                    last_clash_bar.saturating_add(1),
                    suggestion,
                )?);
            }
        }
    }

    Ok(alerts)
}

/// Renders an offline stereo + stem bounce of `state` over `[args.bar_start, args.bar_end)`
/// and computes a validated [`AcousticMetricsReport`] with zero locks held.
pub fn compute_acoustic_metrics_for_state(
    state: &SessionState,
    revision_id: RevisionId,
    has_pending_preview: bool,
    args: &AnalysisBounceMetricsArgs,
) -> Result<AcousticMetricsReport, HarnessError> {
    let sample_rate = state.tempo_map().sample_rate();
    let snapshot = build_bounce_view_snapshot(state, revision_id, has_pending_preview);
    let range = ExportBarRange::new(args.bar_start, args.bar_end)?;
    let (start_sample, frame_count) = compute_export_window(&snapshot, sample_rate, Some(range))?;

    let master_buf = OfflineBounce::render_master_planar(
        &snapshot,
        sample_rate,
        start_sample,
        frame_count,
        &mut |_, _| true,
    )?;

    let (integrated_lufs, short_term_max_lufs) = measure_bs1770_lufs(&master_buf);
    let (true_peak_dbtp, clipped_samples) = measure_true_peak_and_clipping(&master_buf);

    let need_stems = args.include_per_track || snapshot.tracks.len() >= 2;
    let (track_peaks_db, low_end_masking_pairs) = if need_stems {
        let stems = OfflineBounce::render_stems_planar(
            &snapshot,
            sample_rate,
            start_sample,
            frame_count,
            false,
            &mut |_, _| true,
        )?;

        let mut peaks = Vec::new();
        if args.include_per_track {
            peaks.reserve(stems.len());
            for (track_id, stem_buf) in &stems {
                let meter = compute_stereo_peak_rms(&stem_buf.left, &stem_buf.right);
                let peak_lin = meter.peak_l.max(meter.peak_r);
                let rms_lin =
                    (0.5_f32 * (meter.rms_l * meter.rms_l + meter.rms_r * meter.rms_r)).sqrt();
                peaks.push(TrackPeakMetric::new(
                    track_id.clone(),
                    linear_to_dbfs(peak_lin),
                    linear_to_dbfs(rms_lin),
                )?);
            }
        }

        let masking = detect_low_end_masking(
            &snapshot.tracks,
            &stems,
            state.tempo_map(),
            start_sample,
            args.bar_start,
            args.bar_end,
        )?;
        (peaks, masking)
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(AcousticMetricsReport::new(
        args.bar_start,
        args.bar_end,
        integrated_lufs,
        short_term_max_lufs,
        true_peak_dbtp,
        clipped_samples,
        track_peaks_db,
        low_end_masking_pairs,
    )?)
}
