//! Deterministic `IsorScore v1` canonical formatter (`0`-byte-drift round-trip serializer).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use isor_core::{Pitch, TimeSignature};
use isor_protocol::{
    CompiledMidiClip, CompiledMidiNote, GridResolution, HumanizeSpec, ISOR_SCORE_V1_HEADER,
    ScoreClipMode,
};

use crate::humanize::is_clip_loop_periodic;

fn escape_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn format_f32_clean(val: f32) -> String {
    let canonical = if val == 0.0 || !val.is_finite() {
        0.0_f32
    } else {
        val
    };
    let mut s = canonical.to_string();
    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
        s.push_str(".0");
    }
    s
}

fn format_beats_exact(ticks: u64, ticks_per_beat: u32, base_offset: f64) -> String {
    let safe_tpb = f64::from(ticks_per_beat.max(1));
    let val = base_offset + (ticks as f64) / safe_tpb;
    let formatted = format!("{val:.9}");
    if let Some((int_part, frac_part)) = formatted.split_once('.') {
        let trimmed_frac = frac_part.trim_end_matches('0');
        if trimmed_frac.is_empty() {
            format!("{int_part}.0")
        } else {
            format!("{int_part}.{trimmed_frac}")
        }
    } else {
        format!("{formatted}.0")
    }
}

fn format_humanize_diff(target: HumanizeSpec, base: HumanizeSpec) -> Option<String> {
    let mut parts: Vec<String> = Vec::with_capacity(5);
    if target.timing_ms.to_bits() != base.timing_ms.to_bits()
        && (target.timing_ms != 0.0 || base.timing_ms != 0.0)
    {
        parts.push(format!("timing_ms = {}", format_f32_clean(target.timing_ms)));
    }
    if target.velocity_pct.to_bits() != base.velocity_pct.to_bits()
        && (target.velocity_pct != 0.0 || base.velocity_pct != 0.0)
    {
        parts.push(format!(
            "velocity_pct = {}",
            format_f32_clean(target.velocity_pct)
        ));
    }
    if target.strum_ms.to_bits() != base.strum_ms.to_bits()
        && (target.strum_ms != 0.0 || base.strum_ms != 0.0)
    {
        parts.push(format!("strum_ms = {}", format_f32_clean(target.strum_ms)));
    }
    if target.amount.to_bits() != base.amount.to_bits() {
        parts.push(format!("amount = {}", format_f32_clean(target.amount)));
    }
    if target.seed != base.seed {
        parts.push(format!("seed = {}", target.seed));
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("humanize = {{ {} }}", parts.join(", ")))
    }
}

fn drum_lane_label(pitch: Pitch) -> String {
    match pitch.midi() {
        24 => "kick".to_owned(),
        26 => "snare".to_owned(),
        28 => "rim".to_owned(),
        29 => "clap".to_owned(),
        30 => "chh".to_owned(),
        32 => "perc".to_owned(),
        34 => "ohh".to_owned(),
        36 => "kick2".to_owned(),
        38 => "snare2".to_owned(),
        42 => "chh2".to_owned(),
        46 => "ohh2".to_owned(),
        midi => format!("pad_{midi}"),
    }
}

fn match_grid_step_token(velocity: u8, duration_ticks: u64, step_ticks: u64) -> Option<char> {
    let x_acc_dur = (step_ticks.saturating_mul(90) / 100).max(1);
    let x_norm_dur = (step_ticks.saturating_mul(85) / 100).max(1);
    let g_dur = (step_ticks.saturating_mul(65) / 100).max(1);
    let o_dur = (step_ticks.saturating_mul(180) / 100).max(1);

    if velocity == 112 && duration_ticks == x_acc_dur {
        Some('X')
    } else if velocity == 92 && duration_ticks == x_norm_dur {
        Some('x')
    } else if velocity == 52 && duration_ticks == g_dur {
        Some('g')
    } else if velocity == 98 && duration_ticks == o_dur {
        Some('o')
    } else {
        None
    }
}

fn format_notes_bar_lines(
    out: &mut String,
    notes: &[&CompiledMidiNote],
    clip_bar_start: u32,
    pattern_duration_ticks: u64,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
) {
    if notes.is_empty() {
        return;
    }
    let safe_tpb_bar = ticks_per_bar.max(1);
    let max_tick = pattern_duration_ticks.saturating_sub(1);

    let mut by_bar: BTreeMap<u32, Vec<(u64, Pitch, u64, u8)>> = BTreeMap::new();
    for n in notes {
        let clamped_rel = n.authored_start_tick.as_u64().min(max_tick);
        let rel_bar = (clamped_rel / safe_tpb_bar).min(u64::from(u32::MAX)) as u32;
        let bar_num = clip_bar_start.saturating_add(rel_bar);
        let in_bar_tick = clamped_rel % safe_tpb_bar;
        by_bar.entry(bar_num).or_default().push((
            in_bar_tick,
            n.pitch,
            n.duration_ticks.max(1),
            n.authored_velocity,
        ));
    }

    for (bar_num, mut bar_notes) in by_bar {
        bar_notes.sort_unstable();
        let _ = write!(out, "  bar {bar_num}:");
        for (in_bar_tick, pitch, dur_ticks, vel) in bar_notes {
            let start_beat_str = format_beats_exact(in_bar_tick, ticks_per_beat, 1.0);
            let len_beats_str = format_beats_exact(dur_ticks, ticks_per_beat, 0.0);
            let _ = write!(out, " {pitch}:{start_beat_str}:{len_beats_str}@{vel}");
        }
        out.push('\n');
    }
}

fn format_grid_clip_body(
    out: &mut String,
    clip: &CompiledMidiClip,
    pattern_notes: &[&CompiledMidiNote],
    pattern_bars: u32,
    pattern_duration_ticks: u64,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
) {
    let _ = writeln!(out, "grid res={} {{", clip.grid_resolution.as_ratio_str());

    let step_ticks = clip.grid_resolution.step_ticks(clip.ppq);
    if step_ticks == 0 || !ticks_per_bar.is_multiple_of(step_ticks) {
        format_notes_bar_lines(
            out,
            pattern_notes,
            clip.bar_start,
            pattern_duration_ticks,
            ticks_per_beat,
            ticks_per_bar,
        );
        out.push_str("}\n");
        return;
    }

    let steps_per_bar = (ticks_per_bar / step_ticks) as usize;
    let total_steps = steps_per_bar.saturating_mul(pattern_bars as usize);

    let mut by_pitch: BTreeMap<Pitch, Vec<&CompiledMidiNote>> = BTreeMap::new();
    for &n in pattern_notes {
        by_pitch.entry(n.pitch).or_default().push(n);
    }

    let mut fallback_notes: Vec<&CompiledMidiNote> = Vec::new();

    for (pitch, p_notes) in by_pitch {
        let mut step_chars = vec!['.'; total_steps];
        let mut fits_grid = total_steps > 0;

        if fits_grid {
            for n in &p_notes {
                let rt = n.authored_start_tick.as_u64();
                if !rt.is_multiple_of(step_ticks) {
                    fits_grid = false;
                    break;
                }
                let step_idx = (rt / step_ticks) as usize;
                if step_idx >= total_steps || step_chars[step_idx] != '.' {
                    fits_grid = false;
                    break;
                }
                let Some(tok) = match_grid_step_token(n.authored_velocity, n.duration_ticks, step_ticks) else {
                    fits_grid = false;
                    break;
                };
                step_chars[step_idx] = tok;
            }
        }

        if fits_grid {
            let label = drum_lane_label(pitch);
            let _ = write!(out, "  {label} ({pitch}): ");
            for bar_idx in 0..(pattern_bars as usize) {
                if bar_idx > 0 {
                    out.push_str(" | ");
                }
                let bar_start_step = bar_idx * steps_per_bar;
                for s in 0..steps_per_bar {
                    if s > 0 && s.is_multiple_of(4) {
                        out.push(' ');
                    }
                    out.push(step_chars[bar_start_step + s]);
                }
            }
            out.push('\n');
        } else {
            fallback_notes.extend(p_notes);
        }
    }

    format_notes_bar_lines(
        out,
        &fallback_notes,
        clip.bar_start,
        pattern_duration_ticks,
        ticks_per_beat,
        ticks_per_bar,
    );

    out.push_str("}\n");
}

fn format_voicing_clip_body(
    out: &mut String,
    clip: &CompiledMidiClip,
    pattern_notes: &[&CompiledMidiNote],
    pattern_duration_ticks: u64,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
) {
    if clip.grid_resolution == GridResolution::Sixteenth {
        out.push_str("voicing {\n");
    } else {
        let _ = writeln!(
            out,
            "voicing res={} {{",
            clip.grid_resolution.as_ratio_str()
        );
    }

    let safe_tpb_bar = ticks_per_bar.max(1);
    let safe_tpb_beat = u64::from(ticks_per_beat.max(1));
    let max_tick = pattern_duration_ticks.saturating_sub(1);

    let mut grouped: BTreeMap<(u64, u64, u8), Vec<Pitch>> = BTreeMap::new();
    for n in pattern_notes {
        let clamped_rel = n.authored_start_tick.as_u64().min(max_tick);
        grouped
            .entry((clamped_rel, n.duration_ticks.max(1), n.authored_velocity))
            .or_default()
            .push(n.pitch);
    }

    for ((rel_tick, dur_ticks, vel), mut pitches) in grouped {
        pitches.sort_unstable();
        let rel_bar = (rel_tick / safe_tpb_bar).min(u64::from(u32::MAX)) as u32;
        let bar_num = clip.bar_start.saturating_add(rel_bar);
        let in_bar_tick = rel_tick % safe_tpb_bar;
        let beat_num = ((in_bar_tick / safe_tpb_beat) as u8).saturating_add(1);
        let sub_tick = (in_bar_tick % safe_tpb_beat) as u32;

        let pos_str = if sub_tick == 0 {
            format!("{bar_num}.{beat_num}")
        } else if ticks_per_beat.is_multiple_of(2) && sub_tick == ticks_per_beat / 2 {
            format!("{bar_num}.{beat_num}+")
        } else {
            format!("{bar_num}.{beat_num}.{sub_tick}")
        };

        let pitch_list: Vec<String> = pitches.iter().map(ToString::to_string).collect();
        let dur_str = format_beats_exact(dur_ticks, ticks_per_beat, 0.0);
        let _ = writeln!(
            out,
            "  {pos_str} : [{}] * {dur_str} @{vel}",
            pitch_list.join(" ")
        );
    }

    out.push_str("}\n");
}

fn format_notes_clip_body(
    out: &mut String,
    clip: &CompiledMidiClip,
    pattern_notes: &[&CompiledMidiNote],
    pattern_duration_ticks: u64,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
) {
    if clip.grid_resolution == GridResolution::Sixteenth {
        out.push_str("notes {\n");
    } else {
        let _ = writeln!(out, "notes res={} {{", clip.grid_resolution.as_ratio_str());
    }

    format_notes_bar_lines(
        out,
        pattern_notes,
        clip.bar_start,
        pattern_duration_ticks,
        ticks_per_beat,
        ticks_per_bar,
    );

    out.push_str("}\n");
}

fn format_sorted_clip_slice(clips: &[&CompiledMidiClip], time_signature: TimeSignature) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{ISOR_SCORE_V1_HEADER}");

    let Some(&first) = clips.first() else {
        return out;
    };

    let file_groove = first.groove.clone();
    let file_humanize = first.humanize;

    if let Some(ref g) = file_groove {
        let _ = writeln!(out, "groove = {}", escape_quoted(g));
    }
    if let Some(h_line) = format_humanize_diff(file_humanize, HumanizeSpec::default()) {
        let _ = writeln!(out, "{h_line}");
    }

    for &clip in clips {
        out.push('\n');
        let effective_loop_bars = clip
            .loop_bars
            .filter(|_| is_clip_loop_periodic(clip, time_signature));
        let end_bar_excl = clip.end_bar_exclusive();

        let _ = write!(out, "[clip {}", escape_quoted(clip.id.as_str()));
        if clip.name.as_ref() != clip.id.as_str() {
            let _ = write!(out, " name={}", escape_quoted(&clip.name));
        }
        let _ = write!(out, " bars={}..{end_bar_excl}", clip.bar_start);
        if let Some(lb) = effective_loop_bars {
            let _ = write!(out, " loop_bars={lb}");
        }
        out.push_str("]\n");

        if clip.groove != file_groove {
            match clip.groove {
                Some(ref g) => {
                    let _ = writeln!(out, "groove = {}", escape_quoted(g));
                }
                None => {
                    out.push_str("groove = none\n");
                }
            }
        }
        if let Some(h_override) = format_humanize_diff(clip.humanize, file_humanize) {
            let _ = writeln!(out, "{h_override}");
        }

        let ticks_per_beat = time_signature.ticks_per_beat(clip.ppq);
        let ticks_per_bar = time_signature.ticks_per_bar(clip.ppq).max(1);
        let pattern_bars = effective_loop_bars.unwrap_or(clip.length_bars);
        let pattern_duration_ticks = ticks_per_bar
            .saturating_mul(u64::from(pattern_bars))
            .max(1);

        let mut pattern_notes: Vec<&CompiledMidiNote> = clip
            .notes
            .iter()
            .filter(|n| {
                effective_loop_bars.is_none()
                    || n.authored_start_tick.as_u64() < pattern_duration_ticks
            })
            .collect();
        pattern_notes.sort_by_key(|n| {
            (
                n.authored_start_tick,
                n.pitch,
                n.duration_ticks,
                n.authored_velocity,
                n.id,
            )
        });

        match clip.mode {
            ScoreClipMode::Grid => format_grid_clip_body(
                &mut out,
                clip,
                &pattern_notes,
                pattern_bars,
                pattern_duration_ticks,
                ticks_per_beat,
                ticks_per_bar,
            ),
            ScoreClipMode::Voicing => format_voicing_clip_body(
                &mut out,
                clip,
                &pattern_notes,
                pattern_duration_ticks,
                ticks_per_beat,
                ticks_per_bar,
            ),
            ScoreClipMode::Notes => format_notes_clip_body(
                &mut out,
                clip,
                &pattern_notes,
                pattern_duration_ticks,
                ticks_per_beat,
                ticks_per_bar,
            ),
        }
    }

    out
}

/// Serializes a slice of [`CompiledMidiClip`]s into a canonical UTF-8 `IsorScore v1` document
/// with deterministic ordering and float precision (`0`-byte-drift across `save -> load -> save`).
#[must_use]
pub fn format_score(clips: &[CompiledMidiClip], time_signature: TimeSignature) -> String {
    let mut refs: Vec<&CompiledMidiClip> = clips.iter().collect();
    refs.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
    format_sorted_clip_slice(&refs, time_signature)
}

/// Serializes `Arc`-wrapped [`CompiledMidiClip`]s into a canonical UTF-8 `IsorScore v1` document
/// without cloning clip allocations.
#[must_use]
pub fn format_score_arcs(clips: &[Arc<CompiledMidiClip>], time_signature: TimeSignature) -> String {
    let mut refs: Vec<&CompiledMidiClip> = clips.iter().map(Arc::as_ref).collect();
    refs.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));
    format_sorted_clip_slice(&refs, time_signature)
}
