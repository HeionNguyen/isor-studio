//! Closed-loop EBU R128 LUFS, 4x polyphase FIR True-Peak, FFT low-end spectral masking
//! (`40..=160 Hz`), and prioritized `SieveAcousticAlert` acoustic analyzer.

pub mod alerts;
pub mod error;
pub mod lufs;
pub mod masking;
pub mod true_peak;

use std::sync::Arc;

use isor_core::{MAX_SAMPLE_RATE, MIN_SAMPLE_RATE, TempoMap, TrackId};
use isor_protocol::{AcousticReport, OfflineRenderBuffer, TrackPeakMetric, TrackSnapshot};

pub use alerts::build_sieve_acoustic_alerts;
pub use error::AnalysisError;
pub use lufs::{LoudnessMeasurement, SILENCE_FLOOR_DB, measure_ebu_r128_lufs};
pub use masking::detect_fft_low_end_masking;
pub use true_peak::{TruePeakMeasurement, measure_true_peak_4x};

/// Analyzes an offline stereo master bounce and optional per-track stems over `[bar_start, bar_end)`
/// into a validated [`AcousticReport`].
///
/// - Computes ITU-R BS.1770-4 / EBU R128 Integrated & Short-Term Max LUFS on `master`.
/// - Computes 4x oversampled 48-tap polyphase FIR True-Peak & clipping on `master` (and on each
///   stem when `include_per_track` is `true`).
/// - Runs iterative Radix-2 STFT/FFT low-end spectral masking detection (`40..=160 Hz`) when
///   `stems` are supplied.
#[allow(clippy::too_many_arguments)]
pub fn analyze_bounce(
    master: &OfflineRenderBuffer,
    tracks: &[Arc<TrackSnapshot>],
    stems: Option<&[(TrackId, OfflineRenderBuffer)]>,
    tempo_map: &TempoMap,
    start_sample: u64,
    bar_start: u32,
    bar_end: u32,
    include_per_track: bool,
) -> Result<AcousticReport, AnalysisError> {
    if bar_start == 0 || bar_end <= bar_start {
        return Err(AnalysisError::InvalidBarRange { bar_start, bar_end });
    }
    if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&master.sample_rate) {
        return Err(AnalysisError::InvalidSampleRate(master.sample_rate));
    }
    if master.left.len() != master.right.len() {
        return Err(AnalysisError::ChannelLengthMismatch {
            left: master.left.len(),
            right: master.right.len(),
        });
    }

    let loudness = measure_ebu_r128_lufs(master);
    let master_tp = measure_true_peak_4x(master);

    let (track_peaks_db, low_end_masking_pairs) = if let Some(stems_slice) = stems {
        for (_, stem_buf) in stems_slice {
            if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&stem_buf.sample_rate) {
                return Err(AnalysisError::InvalidSampleRate(stem_buf.sample_rate));
            }
            if stem_buf.left.len() != stem_buf.right.len() {
                return Err(AnalysisError::ChannelLengthMismatch {
                    left: stem_buf.left.len(),
                    right: stem_buf.right.len(),
                });
            }
        }

        let mut peaks = Vec::new();
        if include_per_track {
            peaks.reserve(stems_slice.len());
            for (track_id, stem_buf) in stems_slice {
                let stem_tp = measure_true_peak_4x(stem_buf);
                peaks.push(TrackPeakMetric::new_detailed(
                    track_id.clone(),
                    stem_tp.peak_dbfs,
                    stem_tp.rms_dbfs,
                    Some(stem_tp.true_peak_dbtp),
                    stem_tp.clipped_samples,
                )?);
            }
        }

        let masking = detect_fft_low_end_masking(
            tracks,
            stems_slice,
            tempo_map,
            start_sample,
            bar_start,
            bar_end,
        )?;
        (peaks, masking)
    } else {
        (Vec::new(), Vec::new())
    };

    Ok(AcousticReport::new(
        bar_start,
        bar_end,
        loudness.integrated_lufs,
        loudness.short_term_max_lufs,
        master_tp.true_peak_dbtp,
        master_tp.clipped_samples,
        track_peaks_db,
        low_end_masking_pairs,
    )?)
}
