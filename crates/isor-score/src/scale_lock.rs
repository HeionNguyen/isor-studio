//! Tonal Scale-Lock validator (`docs/04-ISOR-FORMAT-AND-SCORE-DSL.md` §3.3.4).

use std::collections::BTreeSet;
use std::sync::Arc;

use isor_core::{BarBeat, ClipId, Pitch, Scale, Tick, TimeSignature};
use isor_protocol::{
    ChordEvent, CompiledMidiClip, ScoreClipMode, ScoreDiagnostic, ScoreDiagnosticKind,
    ScoreDiagnosticSeverity, ScoreSpan,
};

use crate::chord::parse_chord_symbol;

/// Symbolic note candidate annotated with its source `ScoreSpan` for Scale-Lock inspection.
#[derive(Clone, Debug)]
pub struct ScaleLockNoteCandidate {
    pub clip_id: ClipId,
    pub clip_bar_start: u32,
    pub mode: ScoreClipMode,
    pub pitch: Pitch,
    pub authored_start_tick: Tick,
    pub duration_ticks: u64,
    pub span: ScoreSpan,
}

fn bar_beat_to_session_tick(pos: BarBeat, time_signature: TimeSignature, ppq: u32) -> u64 {
    let ticks_per_beat = u64::from(time_signature.ticks_per_beat(ppq));
    let ticks_per_bar = time_signature.ticks_per_bar(ppq);
    u64::from(pos.bar.saturating_sub(1))
        .saturating_mul(ticks_per_bar)
        .saturating_add(u64::from(pos.beat.saturating_sub(1)).saturating_mul(ticks_per_beat))
        .saturating_add(u64::from(pos.tick))
}

fn active_chord_at(
    chords: &[ChordEvent],
    session_tick: u64,
    time_signature: TimeSignature,
    ppq: u32,
) -> Option<&ChordEvent> {
    chords
        .iter()
        .filter_map(|c| {
            let ct = bar_beat_to_session_tick(c.position, time_signature, ppq);
            (ct <= session_tick).then_some((ct, c))
        })
        .max_by_key(|(ct, _)| *ct)
        .map(|(_, c)| c)
}

/// Evaluates Scale-Lock rules across `candidates`, emitting `Warning` diagnostics with
/// `ScaleLockOutOfKey` and `suggested_pitch` for sustained out-of-key notes not justified
/// by the active Global Chord Track event.
#[must_use]
pub fn validate_scale_lock(
    candidates: &[ScaleLockNoteCandidate],
    scale: Scale,
    chords: &[ChordEvent],
    time_signature: TimeSignature,
    ppq: u32,
    is_percussion: bool,
) -> Vec<ScoreDiagnostic> {
    if !scale.scale_lock || is_percussion {
        return Vec::new();
    }

    let ticks_per_beat = u64::from(time_signature.ticks_per_beat(ppq));
    let ticks_per_bar = time_signature.ticks_per_bar(ppq);
    let passing_note_max_ticks = ticks_per_beat / 2;

    let mut warnings = Vec::new();
    let mut seen_spans: BTreeSet<(ClipId, ScoreSpan, Pitch)> = BTreeSet::new();

    for cand in candidates {
        if cand.mode == ScoreClipMode::Grid {
            continue;
        }
        // Chromatic passing notes (`<= 0.5` beat) are exempt.
        if cand.duration_ticks <= passing_note_max_ticks {
            continue;
        }
        let pc = cand.pitch.pitch_class();
        if scale.contains_class(pc) {
            continue;
        }

        let clip_start_session =
            u64::from(cand.clip_bar_start.saturating_sub(1)).saturating_mul(ticks_per_bar);
        let note_session_tick =
            clip_start_session.saturating_add(cand.authored_start_tick.as_u64());

        if let Some(active_chord) =
            active_chord_at(chords, note_session_tick, time_signature, ppq)
            && let Some(parsed) = parse_chord_symbol(&active_chord.symbol)
            && parsed.contains_pitch_class(pc)
        {
            continue;
        }

        if !seen_spans.insert((cand.clip_id.clone(), cand.span, cand.pitch)) {
            continue;
        }

        let suggested = scale.snap_nearest(cand.pitch);
        let msg = format!(
            "pitch {} is outside {} {:?} scale-lock (suggested: {})",
            cand.pitch, scale.root, scale.mode, suggested
        );
        if let Ok(diag) = ScoreDiagnostic::new(
            ScoreDiagnosticSeverity::Warning,
            ScoreDiagnosticKind::ScaleLockOutOfKey,
            cand.span,
            Some(cand.clip_id.clone()),
            msg,
            Some(suggested),
        ) {
            warnings.push(diag);
        }
    }

    warnings
}

/// Evaluates Scale-Lock rules across an already-compiled [`CompiledMidiClip`] (for in-memory
/// mutations such as `UpsertMidiClip`, note edits, or session key/chord changes).
#[must_use]
pub fn validate_clip_scale_lock(
    clip: &CompiledMidiClip,
    scale: Scale,
    chords: &[ChordEvent],
    time_signature: TimeSignature,
    is_percussion: bool,
) -> Vec<ScoreDiagnostic> {
    if !scale.scale_lock || is_percussion || clip.mode == ScoreClipMode::Grid {
        return Vec::new();
    }
    let candidates: Vec<ScaleLockNoteCandidate> = clip
        .notes
        .iter()
        .enumerate()
        .map(|(idx, n)| ScaleLockNoteCandidate {
            clip_id: clip.id.clone(),
            clip_bar_start: clip.bar_start,
            mode: clip.mode,
            pitch: n.pitch,
            authored_start_tick: n.authored_start_tick,
            duration_ticks: n.duration_ticks,
            span: ScoreSpan {
                line: (idx as u32).saturating_add(1),
                column: 1,
                length: 1,
            },
        })
        .collect();
    validate_scale_lock(
        &candidates,
        scale,
        chords,
        time_signature,
        clip.ppq,
        is_percussion,
    )
}

/// Evaluates Scale-Lock rules across a slice of `Arc`-wrapped [`CompiledMidiClip`]s.
#[must_use]
pub fn validate_clips_scale_lock(
    clips: &[Arc<CompiledMidiClip>],
    scale: Scale,
    chords: &[ChordEvent],
    time_signature: TimeSignature,
    is_percussion: bool,
) -> Vec<ScoreDiagnostic> {
    if !scale.scale_lock || is_percussion {
        return Vec::new();
    }
    let mut out = Vec::new();
    for clip in clips {
        out.extend(validate_clip_scale_lock(
            clip,
            scale,
            chords,
            time_signature,
            is_percussion,
        ));
    }
    out
}
