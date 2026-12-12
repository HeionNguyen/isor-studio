//! Thin offline-bounce acoustic coordinator (`analysis.bounce_metrics`) executed strictly
//! outside [`isor_session::SessionBackend`]'s state mutex.
//!
//! All EBU R128 LUFS, 4x polyphase FIR True-Peak, FFT low-end spectral masking (`40..=160 Hz`),
//! and [`SieveAcousticAlert`] generation delegate directly to `isor-analysis`.

use std::sync::Arc;

use isor_analysis::{analyze_bounce, build_sieve_acoustic_alerts};
use isor_core::RevisionId;
use isor_engine::OfflineBounce;
use isor_protocol::{
    AbSlot, AcousticMetricsReport, AcousticReport, AnalysisBounceMetricsArgs, ExportBarRange,
    OfflineRenderBuffer, PreviewAcousticUpdate, SessionViewSnapshot, SieveAcousticAlert,
    TransportMeta,
};
use isor_session::{SessionState, compute_export_window};

use crate::error::HarnessError;

/// Complete offline bounce analysis result across the active state (`PreviewB` or `OriginalA`)
/// and optional baseline (`OriginalA`) state for A/B acoustic comparison.
#[derive(Clone, Debug, PartialEq)]
pub struct BounceAnalysisOutcome {
    pub report: AcousticReport,
    pub base_report: Option<AcousticReport>,
    pub preview_update: PreviewAcousticUpdate,
    pub sieve_alerts: Vec<SieveAcousticAlert>,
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

fn render_and_analyze_state(
    state: &SessionState,
    revision_id: RevisionId,
    has_pending_preview: bool,
    bar_start: u32,
    bar_end: u32,
    include_per_track: bool,
    render_stems: bool,
) -> Result<AcousticReport, HarnessError> {
    let sample_rate = state.tempo_map().sample_rate();
    let snapshot = build_bounce_view_snapshot(state, revision_id, has_pending_preview);
    let range = ExportBarRange::new(bar_start, bar_end)?;
    let (start_sample, frame_count) = compute_export_window(&snapshot, sample_rate, Some(range))?;

    let (master_buf, stems) = if snapshot.tracks.is_empty() {
        (
            OfflineRenderBuffer {
                sample_rate,
                left: Vec::new(),
                right: Vec::new(),
            },
            None,
        )
    } else {
        let master = OfflineBounce::render_master_planar(
            &snapshot,
            sample_rate,
            start_sample,
            frame_count,
            &mut |_, _| true,
        )?;
        let rendered_stems = if render_stems && (include_per_track || snapshot.tracks.len() >= 2) {
            Some(OfflineBounce::render_stems_planar(
                &snapshot,
                sample_rate,
                start_sample,
                frame_count,
                false,
                &mut |_, _| true,
            )?)
        } else {
            None
        };
        (master, rendered_stems)
    };

    Ok(analyze_bounce(
        &master_buf,
        &snapshot.tracks,
        stems.as_deref(),
        state.tempo_map(),
        start_sample,
        bar_start,
        bar_end,
        include_per_track,
    )?)
}

/// Renders an offline stereo + stem bounce of `state` over `[args.bar_start, args.bar_end)`
/// and delegates EBU R128 LUFS, 4x polyphase FIR True-Peak, and FFT low-end masking computation
/// to `isor-analysis` with zero locks held.
pub fn compute_acoustic_metrics_for_state(
    state: &SessionState,
    revision_id: RevisionId,
    has_pending_preview: bool,
    args: &AnalysisBounceMetricsArgs,
) -> Result<AcousticMetricsReport, HarnessError> {
    render_and_analyze_state(
        state,
        revision_id,
        has_pending_preview,
        args.bar_start,
        args.bar_end,
        args.include_per_track,
        true,
    )
}

/// Renders `active_state` (master + stems when needed) and optional `base_state` (master only,
/// over the same `bar_start..bar_end` range) with zero locks held, returning the full
/// [`BounceAnalysisOutcome`] containing A/B [`PreviewAcousticUpdate`] deltas and prioritized
/// [`SieveAcousticAlert`]s.
pub fn compute_acoustic_comparison_for_states(
    active_state: &SessionState,
    base_state: Option<&SessionState>,
    revision_id: RevisionId,
    has_pending_preview: bool,
    args: &AnalysisBounceMetricsArgs,
) -> Result<BounceAnalysisOutcome, HarnessError> {
    let report = render_and_analyze_state(
        active_state,
        revision_id,
        has_pending_preview,
        args.bar_start,
        args.bar_end,
        args.include_per_track,
        true,
    )?;

    let base_report = match base_state {
        Some(base) => Some(render_and_analyze_state(
            base,
            revision_id,
            false,
            args.bar_start,
            args.bar_end,
            false,
            false,
        )?),
        None => None,
    };

    let preview_update = PreviewAcousticUpdate::from_reports(&report, base_report.as_ref())?;
    let sieve_alerts = build_sieve_acoustic_alerts(&report);

    Ok(BounceAnalysisOutcome {
        report,
        base_report,
        preview_update,
        sieve_alerts,
    })
}
