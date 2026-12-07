//! Control-plane `GraphCompiler` translating `SessionViewSnapshot` into pre-allocated `CompiledGraph`s.

use core::f32::consts::PI;
use crate::error::EngineError;
use crate::graph::{
    AudioBlockArena, CompiledGraph, CompiledNoteSpan, CompiledTrack, ScheduledMidiEvent,
    ScheduledNoteKind,
};
use crate::rt::synth::PolySynth;
use isor_core::{BarBeat, TempoMap, Tick, TimeSignature};
use isor_protocol::{
    CompiledMidiClip, LoopRange, MIN_GAIN_DB, SessionViewSnapshot, TrackKind, TrackSnapshot,
    TransportMeta,
};

/// Control-plane compiler producing self-contained `Box<CompiledGraph>` instances.
#[derive(Debug, Default)]
pub struct GraphCompiler;

impl GraphCompiler {
    /// Compiles an immutable [`SessionViewSnapshot`] for `sample_rate` Hz on a non-RT control thread.
    pub fn compile(
        snapshot: &SessionViewSnapshot,
        sample_rate: u32,
    ) -> Result<Box<CompiledGraph>, EngineError> {
        let sr = sample_rate.max(1);
        let tempo_map = TempoMap::new(
            snapshot.transport.bpm,
            snapshot.transport.time_signature,
            snapshot.transport.ppq,
            sr,
        )?;

        let loop_range_samples =
            compile_loop_range_with_map(snapshot.transport.loop_range, &tempo_map)?;

        let any_solo = snapshot.tracks.iter().any(|t| t.solo);
        let default_midi_track_index = select_default_midi_track(&snapshot.tracks, any_solo);

        let mut compiled_tracks = Vec::with_capacity(snapshot.tracks.len());
        for track in snapshot.tracks.iter() {
            compiled_tracks.push(compile_track(
                track,
                any_solo,
                &tempo_map,
                snapshot.transport.time_signature,
                snapshot.transport.ppq,
                sr,
            )?);
        }

        let master_gain_linear = db_to_linear_gain(snapshot.master.gain_db);
        let master_limiter_ceiling_linear =
            db_to_linear_ceiling(snapshot.master.limiter_ceiling_dbtp);
        let arena = AudioBlockArena::new(compiled_tracks.len());

        Ok(Box::new(CompiledGraph {
            sample_rate: sr,
            ppq: snapshot.transport.ppq,
            bpm: snapshot.transport.bpm,
            time_signature: snapshot.transport.time_signature,
            loop_range_samples,
            any_solo,
            default_midi_track_index,
            master_gain_linear,
            master_limiter_ceiling_linear,
            tracks: compiled_tracks.into_boxed_slice(),
            arena,
            last_rendered_playhead: None,
        }))
    }

    /// Computes sample-accurate `[start_sample, end_sample)` loop bounds from [`TransportMeta`].
    pub fn compile_loop_samples(
        transport: &TransportMeta,
        sample_rate: u32,
    ) -> Result<Option<(u64, u64)>, EngineError> {
        let sr = sample_rate.max(1);
        let tempo_map = TempoMap::new(transport.bpm, transport.time_signature, transport.ppq, sr)?;
        compile_loop_range_with_map(transport.loop_range, &tempo_map)
    }
}

fn compile_loop_range_with_map(
    loop_range: Option<LoopRange>,
    tempo_map: &TempoMap,
) -> Result<Option<(u64, u64)>, EngineError> {
    let Some(lr) = loop_range else {
        return Ok(None);
    };
    lr.validate()?;
    if !lr.enabled {
        return Ok(None);
    }
    let start_sample = tempo_map
        .bar_beat_to_sample(BarBeat::new(lr.start_bar, 1, 0))?
        .as_u64();
    let end_sample = tempo_map
        .bar_beat_to_sample(BarBeat::new(lr.end_bar, 1, 0))?
        .as_u64();
    if end_sample > start_sample {
        Ok(Some((start_sample, end_sample)))
    } else {
        Ok(None)
    }
}

fn select_default_midi_track(tracks: &[std::sync::Arc<TrackSnapshot>], any_solo: bool) -> Option<usize> {
    let mut first_midi = None;
    for (idx, track) in tracks.iter().enumerate() {
        if track.kind == TrackKind::Midi {
            if first_midi.is_none() {
                first_midi = Some(idx);
            }
            let audible = !track.mute && (!any_solo || track.solo);
            if audible {
                return Some(idx);
            }
        }
    }
    first_midi
}

fn compile_track(
    track: &TrackSnapshot,
    any_solo: bool,
    tempo_map: &TempoMap,
    time_signature: TimeSignature,
    session_ppq: u32,
    sample_rate: u32,
) -> Result<CompiledTrack, EngineError> {
    let audible = !track.mute && (!any_solo || track.solo);
    let gain_linear = db_to_linear_gain(track.gain_db);
    let (pan_l, pan_r) = constant_power_pan(track.pan);
    let gain_l = gain_linear * pan_l;
    let gain_r = gain_linear * pan_r;

    let mut events = Vec::new();
    let mut spans = Vec::new();

    if track.kind == TrackKind::Midi {
        for clip in track.clips.iter() {
            compile_clip_notes(
                clip,
                tempo_map,
                time_signature,
                session_ppq,
                &mut events,
                &mut spans,
            )?;
        }
    }

    events.sort_by(|a, b| {
        a.sample_pos
            .cmp(&b.sample_pos)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.pitch.cmp(&b.pitch))
    });
    spans.sort_by(|a, b| {
        a.start_sample
            .cmp(&b.start_sample)
            .then_with(|| a.end_sample.cmp(&b.end_sample))
            .then_with(|| a.pitch.cmp(&b.pitch))
    });

    Ok(CompiledTrack {
        kind: track.kind,
        is_percussion: track.is_percussion(),
        mute: track.mute,
        solo: track.solo,
        audible,
        gain_l,
        gain_r,
        events: events.into_boxed_slice(),
        spans: spans.into_boxed_slice(),
        event_cursor: 0,
        synth: PolySynth::new(sample_rate, track.is_percussion()),
    })
}

fn compile_clip_notes(
    clip: &CompiledMidiClip,
    tempo_map: &TempoMap,
    time_signature: TimeSignature,
    session_ppq: u32,
    events: &mut Vec<ScheduledMidiEvent>,
    spans: &mut Vec<CompiledNoteSpan>,
) -> Result<(), EngineError> {
    if clip.notes.is_empty() || clip.length_bars == 0 {
        return Ok(());
    }

    let clip_ppq = clip.ppq.max(8);
    let ticks_per_bar_clip = time_signature.ticks_per_bar(clip_ppq);
    let clip_total_ticks = u64::from(clip.length_bars).saturating_mul(ticks_per_bar_clip);
    let clip_start_session_tick = tempo_map
        .bar_beat_to_tick(BarBeat::new(clip.bar_start, 1, 0))?
        .as_u64();

    let repeat_period_ticks = match clip.loop_bars {
        Some(lb) if lb >= 1 && lb < clip.length_bars => {
            let period = u64::from(lb).saturating_mul(ticks_per_bar_clip);
            let already_expanded = clip.notes.iter().any(|n| {
                n.authored_start_tick.as_u64() >= period || n.start_tick.as_u64() >= period
            });
            if already_expanded || period == 0 {
                None
            } else {
                Some(period)
            }
        }
        _ => None,
    };

    if let Some(period_ticks) = repeat_period_ticks {
        let mut offset_ticks = 0u64;
        while offset_ticks < clip_total_ticks {
            for note in clip.notes.iter() {
                let rel_start = offset_ticks.saturating_add(note.start_tick.as_u64());
                if rel_start >= clip_total_ticks {
                    continue;
                }
                let rel_end = rel_start
                    .saturating_add(note.duration_ticks.max(1))
                    .min(clip_total_ticks);
                push_compiled_note(
                    clip_start_session_tick,
                    rel_start,
                    rel_end,
                    clip_ppq,
                    session_ppq,
                    note.pitch.midi(),
                    note.velocity,
                    tempo_map,
                    events,
                    spans,
                );
            }
            offset_ticks = offset_ticks.saturating_add(period_ticks);
        }
    } else {
        for note in clip.notes.iter() {
            let rel_start = note.start_tick.as_u64();
            if rel_start >= clip_total_ticks {
                continue;
            }
            let rel_end = rel_start
                .saturating_add(note.duration_ticks.max(1))
                .min(clip_total_ticks);
            push_compiled_note(
                clip_start_session_tick,
                rel_start,
                rel_end,
                clip_ppq,
                session_ppq,
                note.pitch.midi(),
                note.velocity,
                tempo_map,
                events,
                spans,
            );
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn push_compiled_note(
    clip_start_session_tick: u64,
    rel_start_clip_tick: u64,
    rel_end_clip_tick: u64,
    clip_ppq: u32,
    session_ppq: u32,
    pitch: u8,
    velocity: u8,
    tempo_map: &TempoMap,
    events: &mut Vec<ScheduledMidiEvent>,
    spans: &mut Vec<CompiledNoteSpan>,
) {
    let scaled_start = scale_ticks(rel_start_clip_tick, clip_ppq, session_ppq);
    let scaled_end = scale_ticks(rel_end_clip_tick, clip_ppq, session_ppq).max(scaled_start + 1);

    let abs_start_tick = Tick::new(clip_start_session_tick.saturating_add(scaled_start));
    let abs_end_tick = Tick::new(clip_start_session_tick.saturating_add(scaled_end));

    let start_sample = tempo_map.tick_to_sample(abs_start_tick).as_u64();
    let end_sample = tempo_map
        .tick_to_sample(abs_end_tick)
        .as_u64()
        .max(start_sample.saturating_add(1));

    events.push(ScheduledMidiEvent {
        sample_pos: start_sample,
        kind: ScheduledNoteKind::NoteOn,
        pitch,
        velocity,
    });
    events.push(ScheduledMidiEvent {
        sample_pos: end_sample,
        kind: ScheduledNoteKind::NoteOff,
        pitch,
        velocity: 0,
    });
    spans.push(CompiledNoteSpan {
        start_sample,
        end_sample,
        pitch,
        velocity,
    });
}

#[inline]
#[must_use]
fn scale_ticks(ticks: u64, from_ppq: u32, to_ppq: u32) -> u64 {
    if from_ppq == to_ppq || from_ppq == 0 {
        ticks
    } else {
        let scaled = (u128::from(ticks) * u128::from(to_ppq)) / u128::from(from_ppq);
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }
}

/// Converts decibels to linear gain (`<= MIN_GAIN_DB` maps to exact silence `0.0`).
#[inline]
#[must_use]
pub fn db_to_linear_gain(db: f32) -> f32 {
    if !db.is_finite() || db <= MIN_GAIN_DB {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// Converts brickwall limiter ceiling `dBTP` (`<= 0.0`) to linear amplitude ceiling.
#[inline]
#[must_use]
pub fn db_to_linear_ceiling(ceiling_dbtp: f32) -> f32 {
    if !ceiling_dbtp.is_finite() {
        1.0
    } else {
        10.0_f32.powf(ceiling_dbtp.clamp(-96.0, 0.0) / 20.0)
    }
}

/// Constant-power stereo pan law (`pan` in `-1.0..=1.0`, center `0.0` -> `cos(pi/4), sin(pi/4)`).
#[inline]
#[must_use]
pub fn constant_power_pan(pan: f32) -> (f32, f32) {
    let clamped = if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    if clamped <= -1.0 {
        (1.0, 0.0)
    } else if clamped >= 1.0 {
        (0.0, 1.0)
    } else if clamped == 0.0 {
        (
            core::f32::consts::FRAC_1_SQRT_2,
            core::f32::consts::FRAC_1_SQRT_2,
        )
    } else {
        let angle = (clamped + 1.0) * 0.25 * PI;
        (angle.cos(), angle.sin())
    }
}
