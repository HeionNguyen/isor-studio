//! Deterministic `960 PPQ` Groove templates, chord Strum roll, and `ChaCha8Rng` Humanizer.

use std::sync::Arc;

use isor_core::{NoteId, Pitch, Tick, TimeSignature};
use isor_protocol::{
    CompiledMidiClip, CompiledMidiNote, FormatError, GridResolution, HumanizeSpec,
    MAX_MIDI_VELOCITY, MIN_MIDI_VELOCITY, ScoreClipMode,
};
use rand_chacha::{
    ChaCha8Rng,
    rand_core::{RngCore, SeedableRng},
};

/// Canonical groove templates supported by `IsorScore v1`.
pub const CANONICAL_GROOVES: [&str; 5] = [
    "straight",
    "boombap-swing-58",
    "mpc-swing-62",
    "neo-soul-laidback",
    "funk-pocket",
];

#[derive(Copy, Clone, Debug)]
struct GrooveProfile {
    /// Forward beat fraction applied to odd `1/16` subdivisions (`0.08` = 58% swing).
    swing_beat_frac: f64,
    /// Pocket/laidback delay in milliseconds applied to chords/notes and non-kick backbeats.
    pocket_ms: f64,
    /// Metric velocity accent on beat 1 in `4/4`.
    beat1_accent: f64,
    /// Metric velocity accent on beat 3 in `4/4`.
    beat3_accent: f64,
}

/// Validates and returns the canonical `&'static str` groove name if recognized.
#[must_use]
pub fn validate_groove_name(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    CANONICAL_GROOVES
        .iter()
        .copied()
        .find(|&g| g.eq_ignore_ascii_case(trimmed))
}

/// Returns `true` if `raw` matches one of [`CANONICAL_GROOVES`].
#[must_use]
pub fn is_valid_groove(raw: &str) -> bool {
    validate_groove_name(raw).is_some()
}

fn groove_profile_for(groove: Option<&str>, humanize: HumanizeSpec) -> GrooveProfile {
    match groove.and_then(validate_groove_name) {
        Some("straight") => GrooveProfile {
            swing_beat_frac: 0.0,
            pocket_ms: 0.0,
            beat1_accent: 3.0,
            beat3_accent: 2.0,
        },
        Some("boombap-swing-58") => GrooveProfile {
            swing_beat_frac: 0.08,
            pocket_ms: 3.0,
            beat1_accent: 5.0,
            beat3_accent: 3.0,
        },
        Some("mpc-swing-62") => GrooveProfile {
            swing_beat_frac: 0.12,
            pocket_ms: 0.0,
            beat1_accent: 5.0,
            beat3_accent: 3.0,
        },
        Some("neo-soul-laidback") => GrooveProfile {
            swing_beat_frac: 0.04,
            pocket_ms: 8.0,
            beat1_accent: 4.0,
            beat3_accent: 2.0,
        },
        Some("funk-pocket") => GrooveProfile {
            swing_beat_frac: 0.06,
            pocket_ms: 5.0,
            beat1_accent: 6.0,
            beat3_accent: 4.0,
        },
        _ => {
            let has_vel_humanize = humanize.velocity_pct > 0.0;
            GrooveProfile {
                swing_beat_frac: 0.0,
                pocket_ms: 0.0,
                beat1_accent: if has_vel_humanize { 3.0 } else { 0.0 },
                beat3_accent: if has_vel_humanize { 2.0 } else { 0.0 },
            }
        }
    }
}

const fn is_kick_pitch(pitch: Pitch) -> bool {
    matches!(pitch.midi(), 23 | 24 | 35 | 36)
}

fn build_note_rng(seed: u64, bar_number: u32, note_index: u32) -> ChaCha8Rng {
    let mut seed_bytes = [0_u8; 32];
    seed_bytes[0..8].copy_from_slice(&seed.to_le_bytes());
    seed_bytes[8..12].copy_from_slice(&bar_number.to_le_bytes());
    seed_bytes[12..16].copy_from_slice(&note_index.to_le_bytes());
    seed_bytes[24..32].copy_from_slice(b"ISORSCv1");
    ChaCha8Rng::from_seed(seed_bytes)
}

fn next_unit_bipolar(rng: &mut ChaCha8Rng) -> f64 {
    let u = (rng.next_u64() >> 11) as f64 * (1.0 / ((1_u64 << 53) as f64));
    u * 2.0 - 1.0
}

/// Un-humanized symbolic note input prior to deterministic Groove/Strum/`ChaCha8Rng` compilation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AuthoredNoteInput {
    pub id: NoteId,
    pub pitch: Pitch,
    pub authored_start_tick: Tick,
    pub duration_ticks: u64,
    pub authored_velocity: u8,
}

/// Deterministically computes humanized `CompiledMidiNote`s from symbolic `authored` coordinates.
///
/// When `humanize.amount == 0.0`, `start_tick == authored_start_tick` (clamped within clip bounds)
/// and `velocity == authored_velocity`.
#[allow(clippy::too_many_arguments)]
pub fn humanize_authored_notes(
    mut inputs: Vec<AuthoredNoteInput>,
    clip_bar_start: u32,
    clip_length_bars: u32,
    mode: ScoreClipMode,
    groove: Option<&str>,
    ppq: u32,
    humanize: HumanizeSpec,
    bpm: f64,
    time_signature: TimeSignature,
) -> Result<Vec<CompiledMidiNote>, FormatError> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }

    let ticks_per_beat = time_signature.ticks_per_beat(ppq);
    let ticks_per_bar = time_signature.ticks_per_bar(ppq).max(1);
    let clip_duration_ticks = ticks_per_bar
        .saturating_mul(u64::from(clip_length_bars))
        .max(1);
    let sixteenth_ticks = GridResolution::Sixteenth.step_ticks(ppq);
    let safe_bpm = if bpm.is_finite() && bpm > 0.0 {
        bpm
    } else {
        120.0
    };
    let ticks_per_ms = (safe_bpm * f64::from(ppq)) / 60_000.0;
    let profile = groove_profile_for(groove, humanize);
    let amount = f64::from(humanize.amount.clamp(0.0, 1.0));

    // Canonical order by `(authored_start_tick, pitch, duration_ticks, authored_velocity, id)`.
    inputs.sort_by_key(|n| {
        (
            n.authored_start_tick,
            n.pitch,
            n.duration_ticks,
            n.authored_velocity,
            n.id,
        )
    });

    // Precompute chord-stack `(note_rank, stack_len)` for notes sharing `authored_start_tick`.
    let mut stack_ranks: Vec<(usize, usize)> = vec![(0, 1); inputs.len()];
    let mut group_start = 0;
    while group_start < inputs.len() {
        let tick = inputs[group_start].authored_start_tick;
        let mut group_end = group_start + 1;
        while group_end < inputs.len() && inputs[group_end].authored_start_tick == tick {
            group_end += 1;
        }
        let stack_len = group_end - group_start;
        for (rank, slot) in stack_ranks[group_start..group_end].iter_mut().enumerate() {
            *slot = (rank, stack_len);
        }
        group_start = group_end;
    }

    let mut out = Vec::with_capacity(inputs.len());
    let mut current_bar: Option<u32> = None;
    let mut note_index_in_bar: u32 = 0;

    for (idx, item) in inputs.iter().enumerate() {
        let rel_bar = (item.authored_start_tick.as_u64() / ticks_per_bar)
            .min(u64::from(u32::MAX)) as u32;
        let bar_number = clip_bar_start.saturating_add(rel_bar);
        if current_bar == Some(bar_number) {
            note_index_in_bar = note_index_in_bar.saturating_add(1);
        } else {
            current_bar = Some(bar_number);
            note_index_in_bar = 0;
        }

        let max_valid_tick = i128::from(clip_duration_ticks.saturating_sub(1));

        if amount == 0.0 {
            let clamped_tick = Tick::new(
                (i128::from(item.authored_start_tick.as_u64())).clamp(0, max_valid_tick) as u64,
            );
            out.push(CompiledMidiNote::new_compiled(
                item.id,
                item.pitch,
                clamped_tick,
                item.duration_ticks,
                item.authored_velocity,
                item.authored_start_tick,
                item.authored_velocity,
            )?);
            continue;
        }

        let in_bar_tick = item.authored_start_tick.as_u64() % ticks_per_bar;

        // 1. Groove Swing on odd 1/16th subdivisions.
        let swing_ticks: i64 = if sixteenth_ticks > 0
            && in_bar_tick.is_multiple_of(sixteenth_ticks)
            && !(in_bar_tick / sixteenth_ticks).is_multiple_of(2)
        {
            (profile.swing_beat_frac * f64::from(ticks_per_beat) * amount).round() as i64
        } else {
            0
        };

        // 2. Laidback / Pocket offset on chords/melody and non-kick backbeats.
        let apply_pocket = match mode {
            ScoreClipMode::Voicing | ScoreClipMode::Notes => true,
            ScoreClipMode::Grid => {
                let beat_zero_based = if ticks_per_beat > 0 {
                    in_bar_tick / u64::from(ticks_per_beat)
                } else {
                    0
                };
                !is_kick_pitch(item.pitch) && !beat_zero_based.is_multiple_of(2)
            }
        };
        let pocket_ticks: i64 = if apply_pocket && profile.pocket_ms != 0.0 {
            (profile.pocket_ms * ticks_per_ms * amount).round() as i64
        } else {
            0
        };

        // 3. Strum roll across pitched chord stacks (`>= 2` notes at identical `authored_start_tick`).
        let (note_rank, stack_len) = stack_ranks[idx];
        let strum_ticks: i64 =
            if mode != ScoreClipMode::Grid && stack_len >= 2 && humanize.strum_ms > 0.0 {
                ((note_rank as f64) * f64::from(humanize.strum_ms) * amount * ticks_per_ms).round()
                    as i64
            } else {
                0
            };

        // 4. Deterministic `ChaCha8Rng` timing & velocity jitter.
        let mut rng = build_note_rng(humanize.seed, bar_number, note_index_in_bar);
        let unit_t = next_unit_bipolar(&mut rng);
        let unit_v = next_unit_bipolar(&mut rng);

        let jitter_ticks: i64 = if humanize.timing_ms > 0.0 {
            (unit_t * f64::from(humanize.timing_ms) * amount * ticks_per_ms).round() as i64
        } else {
            0
        };

        let jitter_vel: i32 = if humanize.velocity_pct > 0.0 {
            (unit_v
                * (f64::from(humanize.velocity_pct) / 100.0)
                * f64::from(item.authored_velocity)
                * amount)
                .round() as i32
        } else {
            0
        };

        // 5. Metric accent on beats 1 and 3 in `4/4`.
        let accent_vel: i32 =
            if time_signature.numerator() == 4 && time_signature.denominator() == 4 {
                if in_bar_tick == 0 {
                    (profile.beat1_accent * amount).round() as i32
                } else if in_bar_tick == 2 * u64::from(ticks_per_beat) {
                    (profile.beat3_accent * amount).round() as i32
                } else {
                    0
                }
            } else {
                0
            };

        let raw_tick = i128::from(item.authored_start_tick.as_u64())
            + i128::from(swing_ticks)
            + i128::from(pocket_ticks)
            + i128::from(strum_ticks)
            + i128::from(jitter_ticks);
        let final_tick = Tick::new(raw_tick.clamp(0, max_valid_tick) as u64);

        let raw_vel = i32::from(item.authored_velocity) + accent_vel + jitter_vel;
        let final_vel =
            raw_vel.clamp(i32::from(MIN_MIDI_VELOCITY), i32::from(MAX_MIDI_VELOCITY)) as u8;

        out.push(CompiledMidiNote::new_compiled(
            item.id,
            item.pitch,
            final_tick,
            item.duration_ticks,
            final_vel,
            item.authored_start_tick,
            item.authored_velocity,
        )?);
    }

    Ok(out)
}

/// Recomputes Groove, Strum, and `ChaCha8Rng` humanization on an existing [`CompiledMidiClip`]
/// from its preserved `authored_start_tick` and `authored_velocity` coordinates.
pub fn rehumanize_clip(
    clip: &CompiledMidiClip,
    bpm: f64,
    time_signature: TimeSignature,
) -> Result<CompiledMidiClip, FormatError> {
    let authored_inputs: Vec<AuthoredNoteInput> = clip
        .notes
        .iter()
        .map(|n| AuthoredNoteInput {
            id: n.id,
            pitch: n.pitch,
            authored_start_tick: n.authored_start_tick,
            duration_ticks: n.duration_ticks,
            authored_velocity: n.authored_velocity,
        })
        .collect();

    let humanized_notes = humanize_authored_notes(
        authored_inputs,
        clip.bar_start,
        clip.length_bars,
        clip.mode,
        clip.groove.as_deref(),
        clip.ppq,
        clip.humanize,
        bpm,
        time_signature,
    )?;

    CompiledMidiClip::new(
        clip.id.clone(),
        Arc::clone(&clip.name),
        clip.bar_start,
        clip.length_bars,
        clip.loop_bars,
        clip.mode,
        clip.grid_resolution,
        clip.groove.clone(),
        clip.ppq,
        clip.humanize,
        humanized_notes,
    )
}

/// Checks whether `clip`'s authored notes repeat cleanly with period `loop_bars`.
#[must_use]
pub fn is_clip_loop_periodic(clip: &CompiledMidiClip, time_signature: TimeSignature) -> bool {
    let Some(lb) = clip.loop_bars else {
        return false;
    };
    if lb == 0 || lb > clip.length_bars {
        return false;
    }
    if lb == clip.length_bars {
        return true;
    }

    let ticks_per_bar = time_signature.ticks_per_bar(clip.ppq);
    let loop_ticks = ticks_per_bar.saturating_mul(u64::from(lb));
    let clip_ticks = ticks_per_bar.saturating_mul(u64::from(clip.length_bars));
    if loop_ticks == 0 {
        return false;
    }

    let mut base_pattern: Vec<(u64, Pitch, u64, u8)> = clip
        .notes
        .iter()
        .filter(|n| n.authored_start_tick.as_u64() < loop_ticks)
        .map(|n| {
            (
                n.authored_start_tick.as_u64(),
                n.pitch,
                n.duration_ticks,
                n.authored_velocity,
            )
        })
        .collect();
    base_pattern.sort_unstable();

    let mut expected_all: Vec<(u64, Pitch, u64, u8)> = Vec::new();
    let mut cycle_offset = 0_u64;
    while cycle_offset < clip_ticks {
        for &(rel_tick, pitch, dur, vel) in &base_pattern {
            let shifted = cycle_offset.saturating_add(rel_tick);
            if shifted < clip_ticks {
                expected_all.push((shifted, pitch, dur, vel));
            }
        }
        cycle_offset = cycle_offset.saturating_add(loop_ticks);
    }
    expected_all.sort_unstable();

    let mut actual_all: Vec<(u64, Pitch, u64, u8)> = clip
        .notes
        .iter()
        .map(|n| {
            (
                n.authored_start_tick.as_u64(),
                n.pitch,
                n.duration_ticks,
                n.authored_velocity,
            )
        })
        .collect();
    actual_all.sort_unstable();

    expected_all == actual_all
}
