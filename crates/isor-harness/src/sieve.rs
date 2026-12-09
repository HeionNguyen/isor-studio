//! Deterministic `<5ms` (on 32 tracks), `<= 400`-token `MusicalContextSieve` generator.

use std::fmt::Write as _;

use isor_core::{ScaleMode, TrackId};
use isor_protocol::{
    FormatError, LoopRange, MusicalContextSieve, MusicalSieveQuery, SIEVE_HEADER_V1,
    SIEVE_MAX_TOKENS_CAP, SessionViewSnapshot, SieveAcousticAlert, TrackKind, TrackSnapshot,
    estimate_sieve_tokens,
};
use isor_session::SessionBackend;

#[derive(Copy, Clone, Default)]
struct TokenBudgetAcc {
    bytes: usize,
    runs: usize,
}

impl TokenBudgetAcc {
    fn from_line(line: &str) -> Self {
        Self {
            bytes: line.len(),
            runs: count_lexical_runs(line.as_bytes()),
        }
    }

    fn with_newline_line(self, line_acc: Self) -> Self {
        let sep = usize::from(self.bytes > 0);
        Self {
            bytes: self
                .bytes
                .saturating_add(sep)
                .saturating_add(line_acc.bytes),
            runs: self.runs.saturating_add(line_acc.runs),
        }
    }

    fn estimated_tokens(self) -> u32 {
        if self.bytes == 0 {
            return 0;
        }
        let byte_est = self.bytes.div_ceil(4);
        byte_est.max(self.runs).min(u32::MAX as usize) as u32
    }
}

fn count_lexical_runs(bytes: &[u8]) -> usize {
    let mut run_tokens: usize = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            run_tokens = run_tokens.saturating_add((i - start).div_ceil(5));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len()
                && !bytes[i].is_ascii_whitespace()
                && !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            run_tokens = run_tokens.saturating_add((i - start).div_ceil(2));
        }
    }
    run_tokens
}

fn scale_mode_label(mode: ScaleMode) -> &'static str {
    match mode {
        ScaleMode::Ionian => "Major",
        ScaleMode::Dorian => "Dorian",
        ScaleMode::Phrygian => "Phrygian",
        ScaleMode::Lydian => "Lydian",
        ScaleMode::Mixolydian => "Mixolydian",
        ScaleMode::Aeolian => "Minor",
        ScaleMode::Locrian => "Locrian",
        ScaleMode::HarmonicMinor => "HarmonicMinor",
        ScaleMode::MelodicMinor => "MelodicMinor",
        ScaleMode::MajorPentatonic => "MajorPent",
        ScaleMode::MinorPentatonic => "MinorPent",
        ScaleMode::Blues => "Blues",
        ScaleMode::Chromatic => "Chromatic",
    }
}

fn resolve_focus_bars(
    snapshot: &SessionViewSnapshot,
    query: &MusicalSieveQuery,
) -> Result<LoopRange, FormatError> {
    if let Some(lr) = query.focus_bars {
        lr.validate()?;
        return Ok(lr);
    }
    if let Some(lr) = snapshot.transport.loop_range {
        lr.validate()?;
        return Ok(lr);
    }
    if let Some(first_sec) = snapshot.sections.first() {
        let end_bar = snapshot
            .sections
            .last()
            .map(|s| s.bar_start.saturating_add(s.length_bars))
            .unwrap_or_else(|| first_sec.bar_start.saturating_add(first_sec.length_bars))
            .clamp(
                first_sec.bar_start.saturating_add(1),
                first_sec.bar_start.saturating_add(16),
            );
        return LoopRange::new(first_sec.bar_start, end_bar, false);
    }
    LoopRange::new(1, 9, false)
}

fn truncate_ascii_clean(s: &str, max_chars: usize) -> &str {
    if s.len() <= max_chars {
        return s;
    }
    let mut cut = max_chars;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

fn format_pan_compact(out: &mut String, pan: f32) {
    let pct = (pan * 100.0).round() as i32;
    if pct == 0 {
        out.push('C');
    } else {
        let _ = write!(out, "{pct:+}%");
    }
}

fn format_track_line(out: &mut String, trk: &TrackSnapshot) {
    out.clear();
    let short_name = truncate_ascii_clean(trk.name.as_ref(), 20);
    let _ = write!(out, "- {} (\"{}\")", trk.id, short_name);

    match trk.kind {
        TrackKind::Midi => {
            let inst_id = match trk.rack {
                Some(ref r) => r.instrument.kind.wire_id(),
                None => {
                    if trk.is_percussion() {
                        "core.inst.drum"
                    } else {
                        "core.inst.keys"
                    }
                }
            };
            let total_bars: u32 = trk
                .clips
                .iter()
                .map(|c| c.length_bars)
                .fold(0_u32, u32::saturating_add);
            let _ = write!(out, " | inst={inst_id} | score={total_bars}bars");
        }
        TrackKind::Audio => {
            let _ = write!(out, " | audio={}clips", trk.audio_clips.len());
        }
        TrackKind::Bus => {
            out.push_str(" | bus");
        }
    }

    let _ = write!(out, " | gain={:.1}dB pan=", trk.gain_db);
    format_pan_compact(out, trk.pan);
    if trk.mute {
        out.push_str(" M");
    }
    if trk.solo {
        out.push_str(" S");
    }
    if let Some(ref sc) = trk.sidechain {
        let _ = write!(out, " | sc<-{}", sc.source_track_id);
    }
}

fn format_alert_line(out: &mut String, alert: &SieveAcousticAlert) {
    out.clear();
    out.push_str("- WARN ");
    out.push_str(truncate_ascii_clean(&alert.kind, 24));
    if let Some((lo, hi)) = alert.band_hz {
        let _ = write!(out, "({lo}..{hi}Hz)");
    }
    out.push_str(": ");
    for (idx, tid) in alert.tracks.iter().take(3).enumerate() {
        if idx > 0 {
            out.push_str(" <-> ");
        }
        out.push_str(tid.as_str());
    }
    if let Some((b0, b1)) = alert.bars {
        let _ = write!(out, " @ {b0}..{b1}");
    }
    let short_sug = truncate_ascii_clean(&alert.suggestion, 48);
    let _ = write!(out, " ({short_sug})");
}

fn track_overlaps_focus(trk: &TrackSnapshot, focus: LoopRange) -> bool {
    let f_start = u64::from(focus.start_bar);
    let f_end = u64::from(focus.end_bar);
    trk.clips
        .iter()
        .any(|c| u64::from(c.bar_start) < f_end && f_start < c.end_bar_exclusive())
        || !trk.audio_clips.is_empty()
}

/// Builds a deterministic [`MusicalContextSieve`] (`<!-- isor-musical-sieve v1 -->`) within
/// `query.max_tokens` (`64..=400`, `< 5ms` on 32-track sessions).
pub fn build_musical_context_sieve(
    snapshot: &SessionViewSnapshot,
    query: &MusicalSieveQuery,
) -> Result<MusicalContextSieve, FormatError> {
    query.validate()?;
    let budget_cap = query.max_tokens.min(SIEVE_MAX_TOKENS_CAP);
    let focus_bars = resolve_focus_bars(snapshot, query)?;

    let mut md = String::with_capacity(1600);
    md.push_str(SIEVE_HEADER_V1);

    let title_short = truncate_ascii_clean(snapshot.transport.title.as_ref(), 24);
    let lock_tag = if snapshot.transport.scale.scale_lock {
        "locked"
    } else {
        "unlocked"
    };
    let mut line_buf = String::with_capacity(192);
    let _ = write!(
        line_buf,
        "[SESSION] name=\"{}\" rev={} bpm={:.1} sig={} key=\"{} {} ({})\"",
        title_short,
        snapshot.revision_id.as_u64(),
        snapshot.transport.bpm,
        snapshot.transport.time_signature,
        snapshot.transport.scale.root,
        scale_mode_label(snapshot.transport.scale.mode),
        lock_tag,
    );

    let mut acc = TokenBudgetAcc::from_line(SIEVE_HEADER_V1)
        .with_newline_line(TokenBudgetAcc::from_line(&line_buf));
    if acc.estimated_tokens() <= budget_cap {
        md.push('\n');
        md.push_str(&line_buf);
    }

    // [FOCUS] line
    line_buf.clear();
    let loop_flag = if snapshot.transport.loop_range.is_some_and(|l| l.enabled) {
        "on"
    } else {
        "off"
    };
    let _ = write!(
        line_buf,
        "[FOCUS] bars={}..{} selected_tracks=[",
        focus_bars.start_bar, focus_bars.end_bar
    );
    for (idx, tid) in query.selected_tracks.iter().take(4).enumerate() {
        if idx > 0 {
            line_buf.push(',');
        }
        let _ = write!(line_buf, "\"{tid}\"");
    }
    if query.selected_tracks.len() > 4 {
        let _ = write!(line_buf, ",+{}", query.selected_tracks.len() - 4);
    }
    let _ = write!(line_buf, "] loop={loop_flag}");

    let next_acc = acc.with_newline_line(TokenBudgetAcc::from_line(&line_buf));
    if next_acc.estimated_tokens() <= budget_cap {
        md.push('\n');
        md.push_str(&line_buf);
        acc = next_acc;
    }

    // Pre-build optional `[ACOUSTIC_ALERTS]` lines so critical mixing warnings are reserved within budget
    // when room permits, before filling lower-priority tracks.
    let mut alert_lines: Vec<(String, TokenBudgetAcc)> = Vec::new();
    let alerts_hdr = "[ACOUSTIC_ALERTS]";
    let alerts_hdr_acc = TokenBudgetAcc::from_line(alerts_hdr);
    if !query.acoustic_alerts.is_empty() {
        let mut probe_acc = acc.with_newline_line(alerts_hdr_acc);
        for alert in query.acoustic_alerts.iter().take(3) {
            format_alert_line(&mut line_buf, alert);
            let l_acc = TokenBudgetAcc::from_line(&line_buf);
            let cand = probe_acc.with_newline_line(l_acc);
            // Leave headroom so [TRACKS] can still render when max_tokens is large, or fit at least 1 alert.
            let reserve_limit = if budget_cap >= 160 {
                budget_cap.saturating_sub(48)
            } else {
                budget_cap.saturating_sub(16)
            };
            if cand.estimated_tokens() <= reserve_limit {
                probe_acc = cand;
                alert_lines.push((line_buf.clone(), l_acc));
            } else {
                break;
            }
        }
    }

    let reserved_alerts_acc = if alert_lines.is_empty() {
        None
    } else {
        Some((alerts_hdr_acc, &alert_lines))
    };

    let fits_with_reserved_alerts = |candidate: TokenBudgetAcc| -> bool {
        let mut total = candidate;
        if let Some((hdr_a, items)) = reserved_alerts_acc {
            total = total.with_newline_line(hdr_a);
            for (_, item_a) in items {
                total = total.with_newline_line(*item_a);
            }
        }
        total.estimated_tokens() <= budget_cap
    };

    // [SECTIONS] line (compact up to 6 sections)
    if !snapshot.sections.is_empty() && budget_cap >= 96 {
        line_buf.clear();
        line_buf.push_str("[SECTIONS] ");
        for (idx, sec) in snapshot.sections.iter().take(6).enumerate() {
            if idx > 0 {
                line_buf.push_str(" | ");
            }
            let end_excl = sec.bar_start.saturating_add(sec.length_bars);
            let sec_name = truncate_ascii_clean(sec.name.as_ref(), 14);
            let _ = write!(line_buf, "{sec_name}({}..{end_excl})", sec.bar_start);
        }
        if snapshot.sections.len() > 6 {
            let _ = write!(line_buf, " | +{}", snapshot.sections.len() - 6);
        }
        let cand = acc.with_newline_line(TokenBudgetAcc::from_line(&line_buf));
        if fits_with_reserved_alerts(cand) {
            md.push('\n');
            md.push_str(&line_buf);
            acc = cand;
        }
    }

    // [CHORDS start..end] line (chords inside focus_bars, fallback up to 8 chords)
    if !snapshot.chords.is_empty() && budget_cap >= 96 {
        line_buf.clear();
        let _ = write!(
            line_buf,
            "[CHORDS {}..{}] ",
            focus_bars.start_bar, focus_bars.end_bar
        );
        let mut count = 0_usize;
        for ch in snapshot.chords.iter().filter(|c| {
            c.position.bar >= focus_bars.start_bar && c.position.bar < focus_bars.end_bar
        }) {
            if count >= 8 {
                line_buf.push_str(" | ...");
                break;
            }
            if count > 0 {
                line_buf.push_str(" | ");
            }
            if ch.position.beat == 1 && ch.position.tick == 0 {
                let _ = write!(line_buf, "{}:{}", ch.position.bar, ch.symbol);
            } else {
                let _ = write!(
                    line_buf,
                    "{}.{}:{}",
                    ch.position.bar, ch.position.beat, ch.symbol
                );
            }
            count += 1;
        }
        if count > 0 {
            let cand = acc.with_newline_line(TokenBudgetAcc::from_line(&line_buf));
            if fits_with_reserved_alerts(cand) {
                md.push('\n');
                md.push_str(&line_buf);
                acc = cand;
            }
        }
    }

    // [TRACKS] prioritized ordering:
    // 0 = explicitly selected in `query.selected_tracks`
    // 1 = referenced in `query.acoustic_alerts`
    // 2 = active clips in `focus_bars` and unmuted
    // 3 = remaining tracks in session order
    let total_tracks = snapshot.tracks.len();
    let mut ordered_indices: Vec<(u8, usize)> = Vec::with_capacity(total_tracks);
    for (idx, trk) in snapshot.tracks.iter().enumerate() {
        let prio = if query.selected_tracks.iter().any(|id| *id == trk.id) {
            0
        } else if query
            .acoustic_alerts
            .iter()
            .any(|a| a.tracks.iter().any(|id| *id == trk.id))
        {
            1
        } else if !trk.mute && track_overlaps_focus(trk, focus_bars) {
            2
        } else {
            3
        };
        ordered_indices.push((prio, idx));
    }
    ordered_indices.sort_by_key(|&(prio, idx)| (prio, idx));

    let mut included_track_count: u32 = 0;
    if total_tracks > 0 {
        let tracks_hdr = "[TRACKS]";
        let hdr_cand = acc.with_newline_line(TokenBudgetAcc::from_line(tracks_hdr));
        if fits_with_reserved_alerts(hdr_cand) {
            md.push('\n');
            md.push_str(tracks_hdr);
            acc = hdr_cand;

            let mut footer_buf = String::with_capacity(32);
            for (pos, &(_, trk_idx)) in ordered_indices.iter().enumerate() {
                let trk = &snapshot.tracks[trk_idx];
                format_track_line(&mut line_buf, trk);
                let trk_acc = TokenBudgetAcc::from_line(&line_buf);
                let remaining_after = total_tracks - (pos + 1);

                let cand_with_trk = acc.with_newline_line(trk_acc);
                let probe_with_footer = if remaining_after > 0 {
                    footer_buf.clear();
                    let _ = write!(footer_buf, "- ... +{remaining_after} more");
                    cand_with_trk.with_newline_line(TokenBudgetAcc::from_line(&footer_buf))
                } else {
                    cand_with_trk
                };

                if fits_with_reserved_alerts(probe_with_footer) {
                    md.push('\n');
                    md.push_str(&line_buf);
                    acc = cand_with_trk;
                    included_track_count = included_track_count.saturating_add(1);
                } else {
                    break;
                }
            }

            let truncated_now = (total_tracks as u32).saturating_sub(included_track_count);
            if truncated_now > 0 {
                footer_buf.clear();
                let _ = write!(footer_buf, "- ... +{truncated_now} more");
                let footer_cand = acc.with_newline_line(TokenBudgetAcc::from_line(&footer_buf));
                if fits_with_reserved_alerts(footer_cand) {
                    md.push('\n');
                    md.push_str(&footer_buf);
                    acc = footer_cand;
                }
            }
        }
    }

    if !alert_lines.is_empty() {
        let with_hdr = acc.with_newline_line(alerts_hdr_acc);
        if with_hdr.estimated_tokens() <= budget_cap {
            md.push('\n');
            md.push_str(alerts_hdr);
            acc = with_hdr;
            for (al_line, al_acc) in &alert_lines {
                let next_a = acc.with_newline_line(*al_acc);
                if next_a.estimated_tokens() <= budget_cap {
                    md.push('\n');
                    md.push_str(al_line);
                    acc = next_a;
                }
            }
        }
    }

    // Final invariant verification against `isor_protocol::estimate_sieve_tokens`.
    while estimate_sieve_tokens(&md) > budget_cap {
        if let Some(last_nl) = md.rfind('\n') {
            let removed = &md[last_nl + 1..];
            if removed.starts_with("- ")
                && !removed.starts_with("- ... +")
                && !removed.starts_with("- WARN ")
            {
                included_track_count = included_track_count.saturating_sub(1);
            }
            md.truncate(last_nl);
        } else {
            break;
        }
    }

    let truncated_track_count = (total_tracks as u32).saturating_sub(included_track_count);
    let selected_tracks: Vec<TrackId> = query.selected_tracks.clone();
    MusicalContextSieve::new(
        snapshot.revision_id,
        focus_bars,
        selected_tracks,
        included_track_count,
        truncated_track_count,
        md,
    )
}

/// Convenience helper reading the latest [`SessionViewSnapshot`] from [`SessionBackend`]
/// without holding any mutex during sieve formatting.
pub fn build_musical_context_sieve_from_backend(
    backend: &SessionBackend,
    query: &MusicalSieveQuery,
) -> Result<MusicalContextSieve, FormatError> {
    let snap = backend.snapshot();
    build_musical_context_sieve(&snap, query)
}
