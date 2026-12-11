//! Prioritized deterministic [`SieveAcousticAlert`] generator for `[ACOUSTIC_ALERTS]`
//! injection into `MusicalContextSieve`.

use std::collections::BTreeSet;

use isor_core::TrackId;
use isor_protocol::{
    AcousticReport, LowEndMaskingAlert, SieveAcousticAlert, TRUE_PEAK_WARNING_THRESHOLD_DBTP,
    TrackPeakMetric,
};

/// Maximum number of alerts emitted into a prioritized sieve alert list.
const MAX_SIEVE_ALERTS: usize = 8;
/// Non-clipping track peak threshold (`dBTP` / `dBFS`) above which a `hot_track` advisory fires.
const HOT_TRACK_THRESHOLD_DB: f32 = -1.5;
/// Track discrete peak threshold (`dBFS`) at or below which a `silent_track` advisory fires
/// when the master bounce itself contains active audio (`integrated_lufs > -70.0`).
const SILENT_TRACK_THRESHOLD_DBFS: f32 = -96.0;
const ACTIVE_MIX_LUFS_FLOOR: f32 = -70.0;

fn effective_track_peak(metric: &TrackPeakMetric) -> f32 {
    metric.true_peak_dbtp.unwrap_or(metric.peak_dbfs)
}

fn push_validated_alert(
    out: &mut Vec<SieveAcousticAlert>,
    kind: &str,
    band_hz: Option<(u32, u32)>,
    tracks: Vec<TrackId>,
    bars: Option<(u32, u32)>,
    suggestion: String,
) {
    if out.len() >= MAX_SIEVE_ALERTS {
        return;
    }
    if let Ok(alert) = SieveAcousticAlert::new(kind, band_hz, tracks, bars, suggestion) {
        out.push(alert);
    }
}

/// Builds a deterministically prioritized list of validated [`SieveAcousticAlert`]s from an
/// [`AcousticReport`].
///
/// Priority order:
/// 1. Master clipping (`"master_clipping"`) or master True-Peak over `-0.3 dBTP` (`"master_true_peak"`).
/// 2. Per-track clipping (`track_peaks_db` where `is_clipping()`, `"track_clipping"`), ordered by
///    peak level descending then `track_id` ascending.
/// 3. Low-end spectral masking pairs (`"low_end_masking"`), ordered by `overlap_db` descending then
///    `(track_a, track_b, bar_start)` ascending.
/// 4. Hot (`> -1.5 dBTP`, non-clipping) and silent (`<= -96.0 dBFS` in an active mix) track
///    advisories while remaining alert budget permits.
#[must_use]
pub fn build_sieve_acoustic_alerts(report: &AcousticReport) -> Vec<SieveAcousticAlert> {
    let mut alerts = Vec::new();
    let report_bars = (report.bar_start > 0 && report.bar_end > report.bar_start)
        .then_some((report.bar_start, report.bar_end));

    // Priority 1: Master clipping / True-Peak over -0.3 dBTP.
    if (report.clipped_samples > 0 || report.true_peak_dbtp > TRUE_PEAK_WARNING_THRESHOLD_DBTP)
        && let Ok(master_id) = TrackId::new("master")
    {
        if report.clipped_samples > 0 {
            push_validated_alert(
                &mut alerts,
                "master_clipping",
                None,
                vec![master_id],
                report_bars,
                format!(
                    "{:+.1}dBTP ({} clips); reduce master/track gain",
                    report.true_peak_dbtp, report.clipped_samples
                ),
            );
        } else {
            push_validated_alert(
                &mut alerts,
                "master_true_peak",
                None,
                vec![master_id],
                report_bars,
                format!(
                    "{:+.1}dBTP > {TRUE_PEAK_WARNING_THRESHOLD_DBTP:.1}dBTP; trim headroom",
                    report.true_peak_dbtp
                ),
            );
        }
    }

    // Priority 2: Per-track clipping (`track_peaks_db` where `is_clipping()`).
    let mut clipping_tracks: Vec<&TrackPeakMetric> = report
        .track_peaks_db
        .iter()
        .filter(|m| m.is_clipping())
        .collect();
    clipping_tracks.sort_by(|a, b| {
        effective_track_peak(b)
            .total_cmp(&effective_track_peak(a))
            .then_with(|| a.track_id.cmp(&b.track_id))
    });
    let mut seen_clip_tracks = BTreeSet::new();
    for metric in clipping_tracks {
        if alerts.len() >= MAX_SIEVE_ALERTS {
            break;
        }
        if !seen_clip_tracks.insert(metric.track_id.clone()) {
            continue;
        }
        let tp = effective_track_peak(metric);
        let suggestion = if metric.clipped_samples > 0 {
            format!(
                "{tp:+.1}dBTP ({} clips); lower strip gain",
                metric.clipped_samples
            )
        } else {
            format!("{tp:+.1}dBTP > {TRUE_PEAK_WARNING_THRESHOLD_DBTP:.1}dBTP; lower strip gain")
        };
        push_validated_alert(
            &mut alerts,
            "track_clipping",
            None,
            vec![metric.track_id.clone()],
            report_bars,
            suggestion,
        );
    }

    // Priority 3: Low-end masking pairs.
    let mut masking_pairs: Vec<&LowEndMaskingAlert> = report.low_end_masking_pairs.iter().collect();
    masking_pairs.sort_by(|a, b| {
        b.overlap_db
            .unwrap_or(-120.0)
            .total_cmp(&a.overlap_db.unwrap_or(-120.0))
            .then_with(|| a.track_a.cmp(&b.track_a))
            .then_with(|| a.track_b.cmp(&b.track_b))
            .then_with(|| a.bar_start.cmp(&b.bar_start))
    });
    for pair in masking_pairs {
        if alerts.len() >= MAX_SIEVE_ALERTS {
            break;
        }
        let bars = (pair.bar_start > 0 && pair.bar_end > pair.bar_start)
            .then_some((pair.bar_start, pair.bar_end));
        let band = (pair.band_hz.0 > 0 && pair.band_hz.1 > pair.band_hz.0).then_some(pair.band_hz);
        push_validated_alert(
            &mut alerts,
            "low_end_masking",
            band,
            vec![pair.track_a.clone(), pair.track_b.clone()],
            bars,
            pair.suggestion.clone(),
        );
    }

    // Priority 4: Hot / silent track advisories while remaining budget permits.
    if alerts.len() < MAX_SIEVE_ALERTS {
        let mut hot_tracks: Vec<&TrackPeakMetric> = report
            .track_peaks_db
            .iter()
            .filter(|m| !m.is_clipping() && effective_track_peak(m) > HOT_TRACK_THRESHOLD_DB)
            .collect();
        hot_tracks.sort_by(|a, b| {
            effective_track_peak(b)
                .total_cmp(&effective_track_peak(a))
                .then_with(|| a.track_id.cmp(&b.track_id))
        });
        let mut seen_advisory = BTreeSet::new();
        for metric in hot_tracks {
            if alerts.len() >= MAX_SIEVE_ALERTS {
                break;
            }
            if !seen_advisory.insert(metric.track_id.clone()) {
                continue;
            }
            let tp = effective_track_peak(metric);
            push_validated_alert(
                &mut alerts,
                "hot_track",
                None,
                vec![metric.track_id.clone()],
                report_bars,
                format!("hot peak {tp:+.1}dBTP; consider gain trim"),
            );
        }

        if report.integrated_lufs > ACTIVE_MIX_LUFS_FLOOR && alerts.len() < MAX_SIEVE_ALERTS {
            let mut silent_tracks: Vec<&TrackPeakMetric> = report
                .track_peaks_db
                .iter()
                .filter(|m| !m.is_clipping() && m.peak_dbfs <= SILENT_TRACK_THRESHOLD_DBFS)
                .collect();
            silent_tracks.sort_by(|a, b| a.track_id.cmp(&b.track_id));
            for metric in silent_tracks {
                if alerts.len() >= MAX_SIEVE_ALERTS {
                    break;
                }
                if !seen_advisory.insert(metric.track_id.clone()) {
                    continue;
                }
                push_validated_alert(
                    &mut alerts,
                    "silent_track",
                    None,
                    vec![metric.track_id.clone()],
                    report_bars,
                    "silent stem in range; check mute/routing".to_owned(),
                );
            }
        }
    }

    alerts
}
