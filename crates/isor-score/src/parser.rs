//! `IsorScore v1` line/column-exact lexical scanner, recursive-descent parser, and AST compiler.

use std::collections::BTreeSet;
use std::sync::Arc;

use isor_core::{ClipId, NoteId, Pitch, Scale, Tick, TimeSignature};
use isor_protocol::{
    ChordEvent, CompiledMidiClip, DEFAULT_MIDI_VELOCITY, GridResolution, HumanizeSpec,
    ISOR_SCORE_V1_HEADER, MAX_STRUM_MS, MAX_TIMING_JITTER_MS, MAX_VELOCITY_JITTER_PCT,
    ScoreClipMode, ScoreDiagnostic, ScoreDiagnosticKind, ScoreDiagnosticSeverity, ScoreSpan,
};

use crate::chord::parse_chord_symbol;
use crate::humanize::{AuthoredNoteInput, humanize_authored_notes, validate_groove_name};
use crate::scale_lock::{ScaleLockNoteCandidate, validate_scale_lock};

/// Session musical context required to compile and Scale-Lock validate an `IsorScore v1` document.
#[derive(Clone, Debug)]
pub struct ScoreCompileContext<'a> {
    pub bpm: f64,
    pub time_signature: TimeSignature,
    pub ppq: u32,
    pub scale: Scale,
    pub chords: &'a [ChordEvent],
    pub is_percussion: bool,
}

/// Output of `compile_score`, containing compiled MIDI clips and structured `ScoreDiagnostic`s.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreCompileOutput {
    pub clips: Vec<CompiledMidiClip>,
    pub diagnostics: Vec<ScoreDiagnostic>,
}

impl ScoreCompileOutput {
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == ScoreDiagnosticSeverity::Error)
    }
}

#[derive(Copy, Clone, Debug)]
struct SourceLine<'a> {
    line_num: u32,
    code: &'a str,
}

#[derive(Clone, Debug)]
struct ParsedPatternNote {
    pitch: Pitch,
    rel_tick: u64,
    duration_ticks: u64,
    velocity: u8,
    span: ScoreSpan,
}

fn is_musical_sharp(raw_line: &str, hash_idx: usize) -> bool {
    let bytes = raw_line.as_bytes();
    let Some(&prev) = hash_idx.checked_sub(1).and_then(|i| bytes.get(i)) else {
        return false;
    };
    if matches!(prev, b'A'..=b'G' | b'a'..=b'g') {
        return true;
    }
    let next = bytes.get(hash_idx + 1).copied();
    matches!(prev, b'7' | b'9' | b'5' | b'(') && matches!(next, Some(b'5' | b'9' | b'1'))
}

fn strip_comment(raw_line: &str) -> &str {
    let mut in_quotes = false;
    let mut prev_escape = false;
    for (idx, ch) in raw_line.char_indices() {
        if in_quotes {
            if prev_escape {
                prev_escape = false;
            } else if ch == '\\' {
                prev_escape = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == '#' && !is_musical_sharp(raw_line, idx) {
            return &raw_line[..idx];
        }
    }
    raw_line
}

fn make_span(line_num: u32, full_line: &str, start_byte: usize, end_byte: usize) -> ScoreSpan {
    let safe_start = start_byte.min(full_line.len());
    let safe_end = end_byte.max(safe_start).min(full_line.len());
    let col_chars = full_line
        .get(..safe_start)
        .map_or(0, |s| s.chars().count()) as u32
        + 1;
    let len_chars = full_line
        .get(safe_start..safe_end)
        .map_or(0, |s| s.chars().count())
        .max(1) as u32;
    ScoreSpan {
        line: line_num.max(1),
        column: col_chars.max(1),
        length: len_chars.max(1),
    }
}

fn trimmed_bounds(s: &str, base_offset: usize) -> (usize, usize, &str) {
    let total_len = s.len();
    let trimmed_start_str = s.trim_start();
    let leading = total_len - trimmed_start_str.len();
    let trimmed = trimmed_start_str.trim_end();
    let start = base_offset + leading;
    let end = start + trimmed.len();
    (start, end, trimmed)
}

fn push_diag(
    out: &mut Vec<ScoreDiagnostic>,
    severity: ScoreDiagnosticSeverity,
    kind: ScoreDiagnosticKind,
    span: ScoreSpan,
    clip_id: Option<ClipId>,
    message: impl Into<Arc<str>>,
) {
    if let Ok(d) = ScoreDiagnostic::new(severity, kind, span, clip_id, message, None) {
        out.push(d);
    }
}

fn parse_quoted_literal(
    line_num: u32,
    full_line: &str,
    val_start: usize,
    val_end: usize,
) -> Result<String, (ScoreSpan, String)> {
    let raw = full_line.get(val_start..val_end).unwrap_or("");
    let span = make_span(line_num, full_line, val_start, val_end);
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return Err((span, format!("expected quoted string literal, found '{raw}'")));
    }
    let inner = &raw[1..raw.len() - 1];
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => unescaped.push('"'),
                Some('\\') => unescaped.push('\\'),
                Some(other) => {
                    unescaped.push('\\');
                    unescaped.push(other);
                }
                None => {
                    return Err((span, "unterminated escape sequence in string literal".to_owned()));
                }
            }
        } else if c == '"' {
            return Err((span, "unescaped quote inside string literal".to_owned()));
        } else {
            unescaped.push(c);
        }
    }
    Ok(unescaped)
}

/// Parses `groove = "<name>"` or `groove = none` starting after `groove`.
fn parse_groove_assignment(
    line: SourceLine<'_>,
    eq_rhs_offset: usize,
    clip_id: Option<&ClipId>,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) -> Option<Option<Arc<str>>> {
    let rhs_slice = line.code.get(eq_rhs_offset..).unwrap_or("");
    let (v_start, v_end, v_trim) = trimmed_bounds(rhs_slice, eq_rhs_offset);
    let val_span = make_span(line.line_num, line.code, v_start, v_end);

    if v_trim.is_empty() {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidGrooveOrHumanize,
            val_span,
            clip_id.cloned(),
            "missing groove template value after '='",
        );
        return None;
    }

    if v_trim.eq_ignore_ascii_case("none") {
        return Some(None);
    }

    match parse_quoted_literal(line.line_num, line.code, v_start, v_end) {
        Ok(raw_name) => match validate_groove_name(&raw_name) {
            Some(canonical) => Some(Some(Arc::from(canonical))),
            None => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                    val_span,
                    clip_id.cloned(),
                    format!(
                        "unknown groove template '{raw_name}' (expected one of: straight, boombap-swing-58, mpc-swing-62, neo-soul-laidback, funk-pocket)"
                    ),
                );
                None
            }
        },
        Err((sp, msg)) => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                sp,
                clip_id.cloned(),
                msg,
            );
            None
        }
    }
}

/// Parses `humanize = { ... }`, supporting both single-line and multi-line brace blocks.
fn parse_humanize_block(
    lines: &[SourceLine<'_>],
    start_line_idx: usize,
    rhs_byte_offset: usize,
    base_spec: HumanizeSpec,
    clip_id: Option<&ClipId>,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) -> (Option<HumanizeSpec>, usize) {
    let first_line = lines[start_line_idx];
    let first_rhs = first_line.code.get(rhs_byte_offset..).unwrap_or("");
    let (b_start, b_end, b_trim) = trimmed_bounds(first_rhs, rhs_byte_offset);
    if !b_trim.starts_with('{') {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidGrooveOrHumanize,
            make_span(first_line.line_num, first_line.code, b_start, b_end),
            clip_id.cloned(),
            "expected '{ ... }' table for humanize specification",
        );
        return (None, start_line_idx + 1);
    }

    // Collect comma-separated segments with exact `(line_idx, start_byte, end_byte)` coordinates.
    let mut entries: Vec<(usize, usize, usize)> = Vec::new();
    let mut cur_line_idx = start_line_idx;
    let mut cur_byte_pos = b_start + 1; // right after '{'
    let mut found_close = false;
    let mut seg_line = cur_line_idx;
    let mut seg_start = cur_byte_pos;

    while cur_line_idx < lines.len() {
        let ln = lines[cur_line_idx];
        let slice = ln.code.get(cur_byte_pos..).unwrap_or("");
        for (rel_idx, ch) in slice.char_indices() {
            let abs_idx = cur_byte_pos + rel_idx;
            if ch == ',' {
                if seg_line == cur_line_idx {
                    entries.push((seg_line, seg_start, abs_idx));
                }
                seg_line = cur_line_idx;
                seg_start = abs_idx + 1;
            } else if ch == '}' {
                if seg_line == cur_line_idx {
                    entries.push((seg_line, seg_start, abs_idx));
                }
                let trailing = ln.code.get(abs_idx + 1..).unwrap_or("");
                let (t_s, t_e, t_trim) = trimmed_bounds(trailing, abs_idx + 1);
                if !t_trim.is_empty() {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(ln.line_num, ln.code, t_s, t_e),
                        clip_id.cloned(),
                        format!("unexpected trailing tokens '{t_trim}' after '}}'"),
                    );
                }
                found_close = true;
                break;
            }
        }
        if found_close {
            break;
        }
        if seg_line == cur_line_idx {
            entries.push((seg_line, seg_start, ln.code.len()));
        }
        cur_line_idx += 1;
        cur_byte_pos = 0;
        seg_line = cur_line_idx;
        seg_start = 0;
    }

    if !found_close {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            make_span(first_line.line_num, first_line.code, b_start, b_start + 1),
            clip_id.cloned(),
            "unclosed '{' in humanize block",
        );
        return (None, lines.len());
    }

    let mut timing_ms = base_spec.timing_ms;
    let mut velocity_pct = base_spec.velocity_pct;
    let mut strum_ms = base_spec.strum_ms;
    let mut amount = base_spec.amount;
    let mut seed = base_spec.seed;
    let mut had_error = false;

    for (l_idx, e_start, e_end) in entries {
        let ln = lines[l_idx];
        let seg = ln.code.get(e_start..e_end).unwrap_or("");
        let (s_start, s_end, s_trim) = trimmed_bounds(seg, e_start);
        if s_trim.is_empty() {
            continue;
        }
        let Some(eq_rel) = s_trim.find('=') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                make_span(ln.line_num, ln.code, s_start, s_end),
                clip_id.cloned(),
                format!("expected 'key = value' inside humanize block, found '{s_trim}'"),
            );
            had_error = true;
            continue;
        };

        let key_part = &s_trim[..eq_rel];
        let (k_start, k_end, key_trim) = trimmed_bounds(key_part, s_start);
        let val_part = &s_trim[eq_rel + 1..];
        let (v_start, v_end, val_trim) = trimmed_bounds(val_part, s_start + eq_rel + 1);
        let key_span = make_span(ln.line_num, ln.code, k_start, k_end);
        let val_span = make_span(ln.line_num, ln.code, v_start, v_end);

        match key_trim {
            "timing_ms" => match val_trim.parse::<f32>() {
                Ok(v) if v.is_finite() && (0.0..=MAX_TIMING_JITTER_MS).contains(&v) => {
                    timing_ms = v;
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                        val_span,
                        clip_id.cloned(),
                        format!(
                            "invalid humanize.timing_ms '{val_trim}' (expected 0.0..={MAX_TIMING_JITTER_MS})"
                        ),
                    );
                    had_error = true;
                }
            },
            "velocity_pct" => match val_trim.parse::<f32>() {
                Ok(v) if v.is_finite() && (0.0..=MAX_VELOCITY_JITTER_PCT).contains(&v) => {
                    velocity_pct = v;
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                        val_span,
                        clip_id.cloned(),
                        format!(
                            "invalid humanize.velocity_pct '{val_trim}' (expected 0.0..={MAX_VELOCITY_JITTER_PCT})"
                        ),
                    );
                    had_error = true;
                }
            },
            "strum_ms" => match val_trim.parse::<f32>() {
                Ok(v) if v.is_finite() && (0.0..=MAX_STRUM_MS).contains(&v) => {
                    strum_ms = v;
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                        val_span,
                        clip_id.cloned(),
                        format!(
                            "invalid humanize.strum_ms '{val_trim}' (expected 0.0..={MAX_STRUM_MS})"
                        ),
                    );
                    had_error = true;
                }
            },
            "amount" => match val_trim.parse::<f32>() {
                Ok(v) if v.is_finite() && (0.0..=1.0).contains(&v) => {
                    amount = v;
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                        val_span,
                        clip_id.cloned(),
                        format!("invalid humanize.amount '{val_trim}' (expected 0.0..=1.0)"),
                    );
                    had_error = true;
                }
            },
            "seed" => match val_trim.parse::<u64>() {
                Ok(v) => {
                    seed = v;
                }
                Err(_) => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                        val_span,
                        clip_id.cloned(),
                        format!("invalid humanize.seed '{val_trim}' (expected u64 integer)"),
                    );
                    had_error = true;
                }
            },
            other => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                    key_span,
                    clip_id.cloned(),
                    format!("unknown humanize field '{other}'"),
                );
                had_error = true;
            }
        }
    }

    let next_idx = cur_line_idx + 1;
    if had_error {
        return (None, next_idx);
    }

    match HumanizeSpec::new(timing_ms, velocity_pct, strum_ms, amount, seed) {
        Ok(spec) => (Some(spec), next_idx),
        Err(err) => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidGrooveOrHumanize,
                make_span(first_line.line_num, first_line.code, b_start, b_end),
                clip_id.cloned(),
                err.to_string(),
            );
            (None, next_idx)
        }
    }
}

#[derive(Clone, Debug)]
struct ClipHeaderParsed {
    id: ClipId,
    name: Arc<str>,
    bar_start: u32,
    length_bars: u32,
    loop_bars: Option<u32>,
    bars_span: ScoreSpan,
}

fn tokenize_clip_header_items(line_code: &str, inner_start: usize, inner_end: usize) -> Result<Vec<(usize, usize)>, usize> {
    let mut items = Vec::new();
    let slice = line_code.get(inner_start..inner_end).unwrap_or("");
    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let tok_start = inner_start + i;
        let mut in_quotes = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_quotes {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_quotes = false;
                }
            } else if b == b'"' {
                in_quotes = true;
            } else if b.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        if in_quotes {
            return Err(tok_start);
        }
        items.push((tok_start, inner_start + i));
    }
    Ok(items)
}

fn parse_clip_header(
    line: SourceLine<'_>,
    trim_start: usize,
    trim_end: usize,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) -> Option<ClipHeaderParsed> {
    let header_span = make_span(line.line_num, line.code, trim_start, trim_end);
    let trimmed = line.code.get(trim_start..trim_end).unwrap_or("");
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            header_span,
            None,
            "clip header must be enclosed in '[clip ... ]'",
        );
        return None;
    }

    let inner_start = trim_start + 1;
    let inner_end = trim_end - 1;
    let tokens = match tokenize_clip_header_items(line.code, inner_start, inner_end) {
        Ok(t) => t,
        Err(bad_quote_pos) => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line.line_num, line.code, bad_quote_pos, inner_end),
                None,
                "unterminated string literal in clip header",
            );
            return None;
        }
    };

    if tokens.len() < 2 {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            header_span,
            None,
            "expected '[clip \"<clip_id>\" bars=<start>..<end>]'",
        );
        return None;
    }

    let (kw_s, kw_e) = tokens[0];
    if line.code.get(kw_s..kw_e) != Some("clip") {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            make_span(line.line_num, line.code, kw_s, kw_e),
            None,
            "expected 'clip' keyword inside '[...]'",
        );
        return None;
    }

    let (id_s, id_e) = tokens[1];
    let id_span = make_span(line.line_num, line.code, id_s, id_e);
    let raw_id_str = match parse_quoted_literal(line.line_num, line.code, id_s, id_e) {
        Ok(s) => s,
        Err((sp, msg)) => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                sp,
                None,
                msg,
            );
            return None;
        }
    };
    let clip_id = match ClipId::new(raw_id_str) {
        Ok(id) => id,
        Err(err) => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                id_span,
                None,
                err.to_string(),
            );
            return None;
        }
    };

    let mut explicit_name: Option<Arc<str>> = None;
    let mut parsed_bars: Option<(u32, u32, ScoreSpan)> = None;
    let mut parsed_loop: Option<(u32, ScoreSpan)> = None;
    let mut had_error = false;

    for &(attr_s, attr_e) in &tokens[2..] {
        let attr_str = line.code.get(attr_s..attr_e).unwrap_or("");
        let attr_span = make_span(line.line_num, line.code, attr_s, attr_e);
        let Some(eq_rel) = attr_str.find('=') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                attr_span,
                Some(clip_id.clone()),
                format!("expected key=value attribute in clip header, found '{attr_str}'"),
            );
            had_error = true;
            continue;
        };
        let key = &attr_str[..eq_rel];
        let val_s = attr_s + eq_rel + 1;
        let val_e = attr_e;
        let val_str = line.code.get(val_s..val_e).unwrap_or("");
        let val_span = make_span(line.line_num, line.code, val_s, val_e);

        match key {
            "bars" => {
                let Some((s_str, e_str)) = val_str.split_once("..") else {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        val_span,
                        Some(clip_id.clone()),
                        format!("invalid bars range '{val_str}' (expected <start>..<end_exclusive>)"),
                    );
                    had_error = true;
                    continue;
                };
                let start_u64 = s_str.parse::<u64>().ok();
                let end_u64 = e_str.parse::<u64>().ok();
                match (start_u64, end_u64) {
                    (Some(bs), Some(be))
                        if bs >= 1
                            && be > bs
                            && bs <= u64::from(u32::MAX)
                            && (be - bs) <= u64::from(u32::MAX)
                            && (be - 1) <= u64::from(u32::MAX) =>
                    {
                        parsed_bars = Some((bs as u32, (be - bs) as u32, val_span));
                    }
                    _ => {
                        push_diag(
                            diagnostics,
                            ScoreDiagnosticSeverity::Error,
                            ScoreDiagnosticKind::InvalidSpan,
                            val_span,
                            Some(clip_id.clone()),
                            format!(
                                "invalid clip bar span '{val_str}' (require 1 <= start < end and valid u32 bar bounds)"
                            ),
                        );
                        had_error = true;
                    }
                }
            }
            "loop_bars" => match val_str.parse::<u32>() {
                Ok(lb) if lb >= 1 => {
                    parsed_loop = Some((lb, val_span));
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        val_span,
                        Some(clip_id.clone()),
                        format!("invalid loop_bars '{val_str}' (must be integer >= 1)"),
                    );
                    had_error = true;
                }
            },
            "name" => match parse_quoted_literal(line.line_num, line.code, val_s, val_e) {
                Ok(n) if !n.trim().is_empty() => {
                    explicit_name = Some(Arc::from(n.trim()));
                }
                Ok(_) => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        val_span,
                        Some(clip_id.clone()),
                        "clip name must not be empty",
                    );
                    had_error = true;
                }
                Err((sp, msg)) => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        sp,
                        Some(clip_id.clone()),
                        msg,
                    );
                    had_error = true;
                }
            },
            other => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::Syntax,
                    attr_span,
                    Some(clip_id.clone()),
                    format!("unknown clip attribute '{other}'"),
                );
                had_error = true;
            }
        }
    }

    let Some((bar_start, length_bars, bars_span)) = parsed_bars else {
        if !had_error {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                header_span,
                Some(clip_id),
                "clip header is missing required 'bars=<start>..<end>' attribute",
            );
        }
        return None;
    };

    if let Some((lb, lb_span)) = parsed_loop
        && lb > length_bars
    {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidSpan,
            lb_span,
            Some(clip_id),
            format!("loop_bars ({lb}) cannot exceed clip length_bars ({length_bars})"),
        );
        return None;
    }

    if had_error {
        return None;
    }

    let name = explicit_name.unwrap_or_else(|| Arc::from(clip_id.as_str()));
    Some(ClipHeaderParsed {
        id: clip_id,
        name,
        bar_start,
        length_bars,
        loop_bars: parsed_loop.map(|(lb, _)| lb),
        bars_span,
    })
}

type BracedBodySlice<'a> = (u32, &'a str, usize, usize);

/// Extracts `<mode_keyword> [res=<ratio>] {` header and collects interior lines/slices up to matching `}`.
fn collect_braced_mode_body<'a>(
    lines: &'a [SourceLine<'a>],
    start_line_idx: usize,
    mode_kw: &str,
    clip_id: &ClipId,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) -> Option<(GridResolution, Vec<BracedBodySlice<'a>>, usize)> {
    let first = lines[start_line_idx];
    let (t_s, t_e, _) = trimmed_bounds(first.code, 0);
    let after_kw_start = t_s + mode_kw.len();
    let rest = first.code.get(after_kw_start..t_e).unwrap_or("");
    let Some(open_rel) = rest.find('{') else {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            make_span(first.line_num, first.code, t_s, t_e),
            Some(clip_id.clone()),
            format!("expected '{{' to open '{mode_kw}' block"),
        );
        return None;
    };

    let attr_slice = &rest[..open_rel];
    let (a_s, a_e, attr_trim) = trimmed_bounds(attr_slice, after_kw_start);
    let mut resolution = GridResolution::Sixteenth;
    if !attr_trim.is_empty() {
        if let Some(ratio_str) = attr_trim.strip_prefix("res=") {
            let ratio_byte_start = a_s + 4;
            match GridResolution::parse_ratio(ratio_str) {
                Ok(r) => resolution = r,
                Err(_) => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        make_span(first.line_num, first.code, ratio_byte_start, a_e),
                        Some(clip_id.clone()),
                        format!(
                            "unsupported grid resolution '{ratio_str}' (expected 1/8, 1/16, or 1/32)"
                        ),
                    );
                    // Continue collecting body to avoid cascading line errors, then fail clip
                }
            }
        } else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(first.line_num, first.code, a_s, a_e),
                Some(clip_id.clone()),
                format!("unexpected attribute '{attr_trim}' on '{mode_kw}' block (expected res=1/8|1/16|1/32)"),
            );
        }
    }

    let open_abs = after_kw_start + open_rel;
    let mut body_slices: Vec<(u32, &'a str, usize, usize)> = Vec::new();
    let mut idx = start_line_idx;
    let mut cur_offset = open_abs + 1;
    let mut found_close = false;

    while idx < lines.len() {
        let ln = lines[idx];
        let sub = ln.code.get(cur_offset..).unwrap_or("");
        if let Some(close_rel) = sub.find('}') {
            let close_abs = cur_offset + close_rel;
            let (seg_s, seg_e, seg_trim) =
                trimmed_bounds(ln.code.get(cur_offset..close_abs).unwrap_or(""), cur_offset);
            if !seg_trim.is_empty() {
                body_slices.push((ln.line_num, ln.code, seg_s, seg_e));
            }
            let trailing = ln.code.get(close_abs + 1..).unwrap_or("");
            let (tr_s, tr_e, tr_trim) = trimmed_bounds(trailing, close_abs + 1);
            if !tr_trim.is_empty() {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::Syntax,
                    make_span(ln.line_num, ln.code, tr_s, tr_e),
                    Some(clip_id.clone()),
                    format!("unexpected trailing tokens '{tr_trim}' after '}}'"),
                );
            }
            found_close = true;
            idx += 1;
            break;
        }
        let (seg_s, seg_e, seg_trim) = trimmed_bounds(sub, cur_offset);
        if !seg_trim.is_empty() {
            body_slices.push((ln.line_num, ln.code, seg_s, seg_e));
        }
        idx += 1;
        cur_offset = 0;
    }

    if !found_close {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            make_span(first.line_num, first.code, open_abs, open_abs + 1),
            Some(clip_id.clone()),
            format!("unclosed '{{' in '{mode_kw}' block"),
        );
        return None;
    }

    Some((resolution, body_slices, idx))
}

#[allow(clippy::too_many_arguments)]
fn parse_grid_body(
    body_slices: &[(u32, &str, usize, usize)],
    clip_header: &ClipHeaderParsed,
    resolution: GridResolution,
    time_signature: TimeSignature,
    ppq: u32,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) -> Vec<ParsedPatternNote> {
    let mut notes = Vec::new();
    let step_ticks = resolution.step_ticks(ppq);
    let ticks_per_bar = time_signature.ticks_per_bar(ppq);
    let ticks_per_beat = time_signature.ticks_per_beat(ppq);
    let pattern_bars = clip_header.loop_bars.unwrap_or(clip_header.length_bars);
    let pattern_duration_ticks = ticks_per_bar.saturating_mul(u64::from(pattern_bars));

    if step_ticks == 0 || !ticks_per_bar.is_multiple_of(step_ticks) {
        if let Some(&(ln, code, s, e)) = body_slices.first() {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                make_span(ln, code, s, e),
                Some(clip_header.id.clone()),
                format!(
                    "time signature {time_signature} bar length ({ticks_per_bar} ticks) is not divisible by {} step ({step_ticks} ticks)",
                    resolution.as_ratio_str()
                ),
            );
        }
        return notes;
    }

    let steps_per_bar = ticks_per_bar / step_ticks;
    let expected_steps = steps_per_bar.saturating_mul(u64::from(pattern_bars));
    let mut seen_lane_pitches: BTreeSet<Pitch> = BTreeSet::new();

    for &(line_num, full_line, seg_s, seg_e) in body_slices {
        let seg = full_line.get(seg_s..seg_e).unwrap_or("");
        let Some(first_colon_rel) = seg.find(':') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, seg_s, seg_e),
                Some(clip_header.id.clone()),
                "expected '<lane> (<Pitch>): <steps>' inside grid block",
            );
            continue;
        };

        let lhs_pre_colon = &seg[..first_colon_rel];
        // Support fallback exact note syntax (`bar <N>: ...` or `<Pitch>:<StartBeat>:<LengthBeats>@<Vel>`)
        // so Piano Roll arbitrary edits on `Grid`-mode clips round-trip with 0 loss!
        if !lhs_pre_colon.contains('(')
            && (lhs_pre_colon.trim_start().starts_with("bar ")
                || (!lhs_pre_colon.chars().any(char::is_whitespace)
                    && seg[first_colon_rel + 1..].contains(':')))
        {
            parse_notes_line(
                line_num,
                full_line,
                seg_s,
                seg_e,
                clip_header,
                ticks_per_beat,
                ticks_per_bar,
                pattern_bars,
                pattern_duration_ticks,
                &mut notes,
                diagnostics,
            );
            continue;
        }

        let colon_abs = seg_s + first_colon_rel;
        let lhs = &seg[..first_colon_rel];
        let Some(open_p_rel) = lhs.find('(') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, seg_s, colon_abs),
                Some(clip_header.id.clone()),
                "grid lane must declare pad pitch in parentheses, e.g. 'kick (C1): ...'",
            );
            continue;
        };
        let Some(close_p_rel) = lhs.rfind(')') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, seg_s + open_p_rel, colon_abs),
                Some(clip_header.id.clone()),
                "missing closing ')' around grid lane pitch",
            );
            continue;
        };
        if close_p_rel <= open_p_rel {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, seg_s, colon_abs),
                Some(clip_header.id.clone()),
                "malformed parentheses in grid lane declaration",
            );
            continue;
        }

        let label_part = &lhs[..open_p_rel];
        let (lbl_s, lbl_e, lbl_trim) = trimmed_bounds(label_part, seg_s);
        if lbl_trim.is_empty()
            || !lbl_trim
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, lbl_s, lbl_e.max(lbl_s + 1)),
                Some(clip_header.id.clone()),
                format!("invalid grid lane identifier '{lbl_trim}'"),
            );
            continue;
        }

        let after_paren = lhs[close_p_rel + 1..].trim();
        if !after_paren.is_empty() {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(line_num, full_line, seg_s + close_p_rel + 1, colon_abs),
                Some(clip_header.id.clone()),
                "unexpected tokens between ')' and ':' in grid lane",
            );
            continue;
        }

        let pitch_raw = &lhs[open_p_rel + 1..close_p_rel];
        let (p_s, p_e, p_trim) = trimmed_bounds(pitch_raw, seg_s + open_p_rel + 1);
        let pitch_span = make_span(line_num, full_line, p_s, p_e.max(p_s + 1));
        let pitch = match Pitch::parse(p_trim) {
            Ok(p) => p,
            Err(_) => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidPitch,
                    pitch_span,
                    Some(clip_header.id.clone()),
                    format!("invalid grid lane pitch '{p_trim}'"),
                );
                continue;
            }
        };

        if !seen_lane_pitches.insert(pitch) {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidPitch,
                pitch_span,
                Some(clip_header.id.clone()),
                format!("duplicate grid lane for pitch {pitch}"),
            );
            continue;
        }

        let rhs = full_line.get(colon_abs + 1..seg_e).unwrap_or("");
        let (pat_s, pat_e, _) = trimmed_bounds(rhs, colon_abs + 1);
        let pat_span = make_span(line_num, full_line, pat_s, pat_e.max(pat_s + 1));
        let pat_slice = full_line.get(pat_s..pat_e).unwrap_or("");

        let mut step_index: u64 = 0;
        let mut bar_step_count: u64 = 0;
        let mut saw_pipe = false;
        let mut lane_had_err = false;
        let mut lane_notes: Vec<ParsedPatternNote> = Vec::new();

        for (rel_b, ch) in pat_slice.char_indices() {
            let ch_abs = pat_s + rel_b;
            if ch.is_ascii_whitespace() {
                continue;
            }
            if ch == '|' {
                saw_pipe = true;
                if bar_step_count != steps_per_bar {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        make_span(line_num, full_line, ch_abs, ch_abs + 1),
                        Some(clip_header.id.clone()),
                        format!(
                            "grid bar segment before '|' has {bar_step_count} steps (expected {steps_per_bar} at {})",
                            resolution.as_ratio_str()
                        ),
                    );
                    lane_had_err = true;
                    break;
                }
                bar_step_count = 0;
                continue;
            }

            let token_hit: Option<(u8, u64)> = match ch {
                '.' => None,
                'X' => Some((112, (step_ticks.saturating_mul(90) / 100).max(1))),
                'x' => Some((92, (step_ticks.saturating_mul(85) / 100).max(1))),
                'g' => Some((52, (step_ticks.saturating_mul(65) / 100).max(1))),
                'o' => Some((98, (step_ticks.saturating_mul(180) / 100).max(1))),
                other => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(line_num, full_line, ch_abs, ch_abs + other.len_utf8()),
                        Some(clip_header.id.clone()),
                        format!("invalid grid step token '{other}' (expected '.', 'X', 'x', 'g', 'o', or '|')"),
                    );
                    lane_had_err = true;
                    break;
                }
            };

            if let Some((vel, dur)) = token_hit {
                lane_notes.push(ParsedPatternNote {
                    pitch,
                    rel_tick: step_index.saturating_mul(step_ticks),
                    duration_ticks: dur,
                    velocity: vel,
                    span: make_span(line_num, full_line, ch_abs, ch_abs + 1),
                });
            }

            step_index += 1;
            bar_step_count += 1;
        }

        if lane_had_err {
            continue;
        }

        if saw_pipe && bar_step_count != steps_per_bar {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                pat_span,
                Some(clip_header.id.clone()),
                format!(
                    "final grid bar segment has {bar_step_count} steps (expected {steps_per_bar} at {})",
                    resolution.as_ratio_str()
                ),
            );
            continue;
        }

        if step_index != expected_steps {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                pat_span,
                Some(clip_header.id.clone()),
                format!(
                    "grid lane '{lbl_trim}' has {step_index} steps, expected {expected_steps} ({pattern_bars} bar(s) * {steps_per_bar} steps/bar)"
                ),
            );
            continue;
        }

        notes.extend(lane_notes);
    }

    notes
}

fn find_star_outside_brackets(s: &str) -> Option<usize> {
    let mut depth: u32 = 0;
    for (idx, ch) in s.char_indices() {
        match ch {
            '[' => depth = depth.saturating_add(1),
            ']' => depth = depth.saturating_sub(1),
            '*' if depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn parse_voicing_line(
    line_num: u32,
    full_line: &str,
    seg_s: usize,
    seg_e: usize,
    clip_header: &ClipHeaderParsed,
    time_signature: TimeSignature,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
    pattern_bars: u32,
    pattern_duration_ticks: u64,
    prev_voicing: &mut Option<Vec<Pitch>>,
    notes: &mut Vec<ParsedPatternNote>,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) {
    let seg = full_line.get(seg_s..seg_e).unwrap_or("");
    let line_span = make_span(line_num, full_line, seg_s, seg_e);
    let Some(colon_rel) = seg.find(':') else {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            line_span,
            Some(clip_header.id.clone()),
            "voicing event missing ':' separator (expected '<bar>.<beat>[+] : [Pitches] * <beats> [@vel]')",
        );
        return;
    };

    let colon_abs = seg_s + colon_rel;
    let pos_slice = &seg[..colon_rel];
    let (pos_s, pos_e, pos_trim) = trimmed_bounds(pos_slice, seg_s);
    let pos_span = make_span(line_num, full_line, pos_s, pos_e.max(pos_s + 1));

    let (core_pos, has_plus) = match pos_trim.strip_suffix('+') {
        Some(stripped) => (stripped.trim_end(), true),
        None => (pos_trim, false),
    };

    let pos_parts: Vec<&str> = core_pos.split('.').collect();
    let parsed_pos: Option<(u32, u8, u32)> = match pos_parts.as_slice() {
        [b_s, bt_s] => {
            if let (Ok(bar), Ok(beat)) = (b_s.parse::<u32>(), bt_s.parse::<u8>()) {
                let sub = if has_plus { ticks_per_beat / 2 } else { 0 };
                Some((bar, beat, sub))
            } else {
                None
            }
        }
        [b_s, bt_s, tk_s] if !has_plus => {
            if let (Ok(bar), Ok(beat), Ok(sub)) = (
                b_s.parse::<u32>(),
                bt_s.parse::<u8>(),
                tk_s.parse::<u32>(),
            ) {
                Some((bar, beat, sub))
            } else {
                None
            }
        }
        _ => None,
    };

    let Some((bar, beat, sub_tick)) = parsed_pos else {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidSpan,
            pos_span,
            Some(clip_header.id.clone()),
            format!("invalid bar.beat position '{pos_trim}'"),
        );
        return;
    };

    let pattern_end_bar = u64::from(clip_header.bar_start) + u64::from(pattern_bars);
    if bar < clip_header.bar_start
        || u64::from(bar) >= pattern_end_bar
        || beat == 0
        || beat > time_signature.numerator()
        || sub_tick >= ticks_per_beat
    {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidSpan,
            pos_span,
            Some(clip_header.id.clone()),
            format!(
                "position '{pos_trim}' out of clip/meter bounds (bars {}..{}, meter {})",
                clip_header.bar_start, pattern_end_bar, time_signature
            ),
        );
        return;
    }

    let rel_tick = u64::from(bar - clip_header.bar_start)
        .saturating_mul(ticks_per_bar)
        .saturating_add(u64::from(beat - 1).saturating_mul(u64::from(ticks_per_beat)))
        .saturating_add(u64::from(sub_tick));
    if rel_tick >= pattern_duration_ticks {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::InvalidSpan,
            pos_span,
            Some(clip_header.id.clone()),
            format!("position '{pos_trim}' exceeds clip pattern duration"),
        );
        return;
    }

    let rhs_start = colon_abs + 1;
    let rhs = full_line.get(rhs_start..seg_e).unwrap_or("");
    let Some(star_rel) = find_star_outside_brackets(rhs) else {
        push_diag(
            diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::Syntax,
            make_span(line_num, full_line, rhs_start, seg_e),
            Some(clip_header.id.clone()),
            "voicing event missing '* <duration_beats>'",
        );
        return;
    };

    let star_abs = rhs_start + star_rel;
    let target_raw = &rhs[..star_rel];
    let (tgt_s, tgt_e, tgt_trim) = trimmed_bounds(target_raw, rhs_start);
    let tgt_span = make_span(line_num, full_line, tgt_s, tgt_e.max(tgt_s + 1));

    // Parse duration & optional `@velocity` first so we validate both even if pitches have errors.
    let tail_start = star_abs + 1;
    let tail_raw = full_line.get(tail_start..seg_e).unwrap_or("");
    let (dur_slice, dur_base, vel_opt) = match tail_raw.find('@') {
        Some(at_rel) => {
            let at_abs = tail_start + at_rel;
            (
                &tail_raw[..at_rel],
                tail_start,
                Some((at_abs, seg_e)),
            )
        }
        None => (tail_raw, tail_start, None),
    };

    let (d_s, d_e, d_trim) = trimmed_bounds(dur_slice, dur_base);
    let dur_span = make_span(line_num, full_line, d_s, d_e.max(d_s + 1));
    let duration_ticks = match d_trim.parse::<f64>() {
        Ok(beats) if beats.is_finite() && beats > 0.0 => {
            let raw_t = (beats * f64::from(ticks_per_beat)).round();
            if raw_t < 1.0 || raw_t > u64::MAX as f64 {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    dur_span,
                    Some(clip_header.id.clone()),
                    format!("voicing duration '{d_trim}' beats rounds to 0 or overflows ticks"),
                );
                return;
            }
            raw_t as u64
        }
        _ => {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                dur_span,
                Some(clip_header.id.clone()),
                format!("invalid voicing duration '{d_trim}' (expected positive beat count)"),
            );
            return;
        }
    };

    let velocity = if let Some((at_abs, v_end)) = vel_opt {
        let after_at = full_line.get(at_abs + 1..v_end).unwrap_or("");
        let (_, vt_end, vt_trim) = trimmed_bounds(after_at, at_abs + 1);
        let vel_span = make_span(line_num, full_line, at_abs, vt_end.max(at_abs + 1));
        match vt_trim.parse::<i64>() {
            Ok(v) if (1..=127).contains(&v) => v as u8,
            _ => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidVelocity,
                    vel_span,
                    Some(clip_header.id.clone()),
                    format!("invalid MIDI velocity '@{vt_trim}' (must be within 1..=127)"),
                );
                return;
            }
        }
    } else {
        DEFAULT_MIDI_VELOCITY
    };

    // Resolve chord pitches (either `[Pitch1 Pitch2 ...]` or `<ChordSymbol>`).
    if tgt_trim.starts_with('[') || tgt_trim.ends_with(']') {
        if !tgt_trim.starts_with('[') || !tgt_trim.ends_with(']') || tgt_trim.len() < 2 {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                tgt_span,
                Some(clip_header.id.clone()),
                "malformed bracketed voicing '[Pitch1 Pitch2 ...]'",
            );
            return;
        }
        let inner_s = tgt_s + 1;
        let inner_e = tgt_e - 1;
        let inner = full_line.get(inner_s..inner_e).unwrap_or("");

        let mut tok_ranges: Vec<(usize, usize)> = Vec::new();
        let mut cur_tok_start: Option<usize> = None;
        for (rel_b, ch) in inner.char_indices() {
            if ch.is_ascii_whitespace() || ch == ',' {
                if let Some(st) = cur_tok_start.take() {
                    tok_ranges.push((inner_s + st, inner_s + rel_b));
                }
            } else if cur_tok_start.is_none() {
                cur_tok_start = Some(rel_b);
            }
        }
        if let Some(st) = cur_tok_start {
            tok_ranges.push((inner_s + st, inner_e));
        }

        if tok_ranges.is_empty() {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                tgt_span,
                Some(clip_header.id.clone()),
                "voicing pitch list '[]' must contain at least one pitch",
            );
            return;
        }

        let mut chord_pitches: Vec<(Pitch, ScoreSpan)> = Vec::with_capacity(tok_ranges.len());
        let mut pitch_err = false;
        for (ps, pe) in tok_ranges {
            let p_str = full_line.get(ps..pe).unwrap_or("");
            let p_span = make_span(line_num, full_line, ps, pe);
            match Pitch::parse(p_str) {
                Ok(p) => chord_pitches.push((p, p_span)),
                Err(_) => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidPitch,
                        p_span,
                        Some(clip_header.id.clone()),
                        format!("invalid pitch notation '{p_str}' in voicing"),
                    );
                    pitch_err = true;
                }
            }
        }
        if pitch_err {
            return;
        }

        *prev_voicing = Some(chord_pitches.iter().map(|(p, _)| *p).collect());
        for (p, sp) in chord_pitches {
            notes.push(ParsedPatternNote {
                pitch: p,
                rel_tick,
                duration_ticks,
                velocity,
                span: sp,
            });
        }
    } else {
        let Some(parsed_chord) = parse_chord_symbol(tgt_trim) else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidPitch,
                tgt_span,
                Some(clip_header.id.clone()),
                format!("unrecognized chord symbol '{tgt_trim}'"),
            );
            return;
        };
        let voiced = parsed_chord.voice_smooth(prev_voicing.as_deref());
        if voiced.is_empty() {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidPitch,
                tgt_span,
                Some(clip_header.id.clone()),
                format!("chord symbol '{tgt_trim}' produced no valid pitches"),
            );
            return;
        }
        *prev_voicing = Some(voiced.clone());
        for p in voiced {
            notes.push(ParsedPatternNote {
                pitch: p,
                rel_tick,
                duration_ticks,
                velocity,
                span: tgt_span,
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_notes_line(
    line_num: u32,
    full_line: &str,
    seg_s: usize,
    seg_e: usize,
    clip_header: &ClipHeaderParsed,
    ticks_per_beat: u32,
    ticks_per_bar: u64,
    pattern_bars: u32,
    pattern_duration_ticks: u64,
    notes: &mut Vec<ParsedPatternNote>,
    diagnostics: &mut Vec<ScoreDiagnostic>,
) {
    let seg = full_line.get(seg_s..seg_e).unwrap_or("");
    let (t_s, t_e, trimmed) = trimmed_bounds(seg, seg_s);
    if trimmed.is_empty() {
        return;
    }

    // Optional `bar <N>:` prefix
    let (bar_context, tokens_start_byte): (Option<u32>, usize) =
        if let Some(after_bar) = trimmed.strip_prefix("bar")
            && after_bar.starts_with(char::is_whitespace)
        {
            let after_bar_offset = t_s + 3;
            let Some(colon_rel) = after_bar.find(':') else {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::Syntax,
                    make_span(line_num, full_line, t_s, t_e),
                    Some(clip_header.id.clone()),
                    "expected ':' after 'bar <N>' prefix in notes block",
                );
                return;
            };
            let bar_num_raw = &after_bar[..colon_rel];
            let (bn_s, bn_e, bn_trim) = trimmed_bounds(bar_num_raw, after_bar_offset);
            let bn_span = make_span(line_num, full_line, bn_s, bn_e.max(bn_s + 1));
            let pattern_end_bar = u64::from(clip_header.bar_start) + u64::from(pattern_bars);
            match bn_trim.parse::<u32>() {
                Ok(bar_n)
                    if bar_n >= clip_header.bar_start && u64::from(bar_n) < pattern_end_bar =>
                {
                    (Some(bar_n), after_bar_offset + colon_rel + 1)
                }
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        bn_span,
                        Some(clip_header.id.clone()),
                        format!(
                            "bar '{bn_trim}' out of clip range ({}..{})",
                            clip_header.bar_start, pattern_end_bar
                        ),
                    );
                    return;
                }
            }
        } else {
            (None, t_s)
        };

    let tok_region = full_line.get(tokens_start_byte..t_e).unwrap_or("");
    let mut tok_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cur_start: Option<usize> = None;
    for (rel_b, ch) in tok_region.char_indices() {
        if ch.is_ascii_whitespace() || ch == ',' {
            if let Some(st) = cur_start.take() {
                tok_ranges.push((tokens_start_byte + st, tokens_start_byte + rel_b));
            }
        } else if cur_start.is_none() {
            cur_start = Some(rel_b);
        }
    }
    if let Some(st) = cur_start {
        tok_ranges.push((tokens_start_byte + st, t_e));
    }

    for (tok_s, tok_e) in tok_ranges {
        let tok = full_line.get(tok_s..tok_e).unwrap_or("");
        let tok_span = make_span(line_num, full_line, tok_s, tok_e);

        let Some(c1_rel) = tok.find(':') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                tok_span,
                Some(clip_header.id.clone()),
                format!(
                    "invalid note token '{tok}' (expected <Pitch>:<StartBeat>:<LengthBeats>[@<Velocity>])"
                ),
            );
            continue;
        };
        let rest_after_c1 = &tok[c1_rel + 1..];
        let Some(c2_rel_in_rest) = rest_after_c1.find(':') else {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                tok_span,
                Some(clip_header.id.clone()),
                format!(
                    "invalid note token '{tok}' (expected <Pitch>:<StartBeat>:<LengthBeats>[@<Velocity>])"
                ),
            );
            continue;
        };
        let c1_abs = tok_s + c1_rel;
        let c2_abs = c1_abs + 1 + c2_rel_in_rest;

        let tail_after_c2 = &tok[(c1_rel + 1 + c2_rel_in_rest + 1)..];
        if tail_after_c2.contains(':') {
            push_diag(
                diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                tok_span,
                Some(clip_header.id.clone()),
                format!("unexpected extra ':' in note token '{tok}'"),
            );
            continue;
        }

        let pitch_s_str = full_line.get(tok_s..c1_abs).unwrap_or("");
        let pitch_span = make_span(line_num, full_line, tok_s, c1_abs.max(tok_s + 1));
        let pitch = match Pitch::parse(pitch_s_str) {
            Ok(p) => p,
            Err(_) => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidPitch,
                    pitch_span,
                    Some(clip_header.id.clone()),
                    format!("invalid pitch notation '{pitch_s_str}'"),
                );
                continue;
            }
        };

        let beat_s_str = full_line.get(c1_abs + 1..c2_abs).unwrap_or("");
        let beat_span = make_span(line_num, full_line, c1_abs + 1, c2_abs.max(c1_abs + 2));
        let start_beat = match beat_s_str.parse::<f64>() {
            Ok(b) if b.is_finite() && b >= 1.0 => b,
            _ => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    beat_span,
                    Some(clip_header.id.clone()),
                    format!("invalid StartBeat '{beat_s_str}' (must be >= 1.0)"),
                );
                continue;
            }
        };

        let rel_tick = if let Some(bar_n) = bar_context {
            let raw_in_bar = ((start_beat - 1.0) * f64::from(ticks_per_beat)).round();
            if raw_in_bar < 0.0 || raw_in_bar >= ticks_per_bar as f64 {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    beat_span,
                    Some(clip_header.id.clone()),
                    format!("StartBeat '{beat_s_str}' exceeds bar {bar_n} boundary"),
                );
                continue;
            }
            u64::from(bar_n - clip_header.bar_start)
                .saturating_mul(ticks_per_bar)
                .saturating_add(raw_in_bar as u64)
        } else {
            let raw_clip_tick = ((start_beat - 1.0) * f64::from(ticks_per_beat)).round();
            if raw_clip_tick < 0.0 || raw_clip_tick >= pattern_duration_ticks as f64 {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    beat_span,
                    Some(clip_header.id.clone()),
                    format!("StartBeat '{beat_s_str}' exceeds clip duration"),
                );
                continue;
            }
            raw_clip_tick as u64
        };

        let len_vel_start = c2_abs + 1;
        let (len_end, vel_range) = match tail_after_c2.find('@') {
            Some(at_rel) => {
                let at_abs = len_vel_start + at_rel;
                (at_abs, Some((at_abs, tok_e)))
            }
            None => (tok_e, None),
        };

        let len_str = full_line.get(len_vel_start..len_end).unwrap_or("");
        let len_span = make_span(
            line_num,
            full_line,
            len_vel_start,
            len_end.max(len_vel_start + 1),
        );
        let duration_ticks = match len_str.parse::<f64>() {
            Ok(lb) if lb.is_finite() && lb > 0.0 => {
                let rt = (lb * f64::from(ticks_per_beat)).round();
                if rt < 1.0 || rt > u64::MAX as f64 {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidSpan,
                        len_span,
                        Some(clip_header.id.clone()),
                        format!("note LengthBeats '{len_str}' rounds to 0 or overflows ticks"),
                    );
                    continue;
                }
                rt as u64
            }
            _ => {
                push_diag(
                    diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    len_span,
                    Some(clip_header.id.clone()),
                    format!("invalid LengthBeats '{len_str}' (must be > 0.0)"),
                );
                continue;
            }
        };

        let velocity = if let Some((at_abs, v_end)) = vel_range {
            let v_str = full_line.get(at_abs + 1..v_end).unwrap_or("");
            let v_span = make_span(line_num, full_line, at_abs, v_end.max(at_abs + 1));
            match v_str.parse::<i64>() {
                Ok(v) if (1..=127).contains(&v) => v as u8,
                _ => {
                    push_diag(
                        diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::InvalidVelocity,
                        v_span,
                        Some(clip_header.id.clone()),
                        format!("invalid MIDI velocity '@{v_str}' (must be within 1..=127)"),
                    );
                    continue;
                }
            }
        } else {
            DEFAULT_MIDI_VELOCITY
        };

        notes.push(ParsedPatternNote {
            pitch,
            rel_tick,
            duration_ticks,
            velocity,
            span: pitch_span,
        });
    }
}

fn starts_with_keyword_assignment(trimmed: &str, keyword: &str) -> Option<usize> {
    let rest = trimmed.strip_prefix(keyword)?;
    if rest.is_empty() {
        return None;
    }
    let first = rest.as_bytes()[0];
    if !first.is_ascii_whitespace() && first != b'=' {
        return None;
    }
    let eq_rel = rest.find('=')?;
    if !rest[..eq_rel].trim().is_empty() {
        return None;
    }
    Some(keyword.len() + eq_rel + 1)
}

fn starts_with_mode_keyword(trimmed: &str, keyword: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(keyword) else {
        return false;
    };
    rest.starts_with('{') || rest.starts_with(char::is_whitespace)
}

/// Compiles an `IsorScore v1` UTF-8 document into sorted `CompiledMidiClip`s and `ScoreDiagnostic`s.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn compile_score(source: &str, ctx: &ScoreCompileContext<'_>) -> ScoreCompileOutput {
    let mut diagnostics: Vec<ScoreDiagnostic> = Vec::new();
    let lines: Vec<SourceLine<'_>> = source
        .split('\n')
        .enumerate()
        .map(|(idx, raw)| {
            let no_cr = raw.strip_suffix('\r').unwrap_or(raw);
            SourceLine {
                line_num: (idx as u32).saturating_add(1),
                code: strip_comment(no_cr),
            }
        })
        .collect();

    // 1. Validate `@isor-score v1` header on the first non-blank, non-comment line.
    let Some(header_line_idx) = lines.iter().position(|l| !l.code.trim().is_empty()) else {
        push_diag(
            &mut diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::UnsupportedHeader,
            ScoreSpan {
                line: 1,
                column: 1,
                length: 1,
            },
            None,
            format!("empty score document; expected '{ISOR_SCORE_V1_HEADER}' header"),
        );
        return ScoreCompileOutput {
            clips: Vec::new(),
            diagnostics,
        };
    };

    let header_ln = lines[header_line_idx];
    let (h_s, h_e, h_trim) = trimmed_bounds(header_ln.code, 0);
    if h_trim != ISOR_SCORE_V1_HEADER {
        push_diag(
            &mut diagnostics,
            ScoreDiagnosticSeverity::Error,
            ScoreDiagnosticKind::UnsupportedHeader,
            make_span(header_ln.line_num, header_ln.code, h_s, h_e),
            None,
            format!("expected '{ISOR_SCORE_V1_HEADER}' header, found '{h_trim}'"),
        );
        return ScoreCompileOutput {
            clips: Vec::new(),
            diagnostics,
        };
    }

    // 2. Parse file-level defaults (`groove`, `humanize`) and `[clip ...]` blocks.
    let mut default_groove: Option<Arc<str>> = None;
    let mut default_humanize = HumanizeSpec::default();

    let mut line_idx = header_line_idx + 1;
    while line_idx < lines.len() {
        let ln = lines[line_idx];
        let (t_s, t_e, trimmed) = trimmed_bounds(ln.code, 0);
        if trimmed.is_empty() {
            line_idx += 1;
            continue;
        }
        if trimmed.starts_with('[') {
            break;
        }
        if let Some(rhs_rel) = starts_with_keyword_assignment(trimmed, "groove") {
            if let Some(g) =
                parse_groove_assignment(ln, t_s + rhs_rel, None, &mut diagnostics)
            {
                default_groove = g;
            }
            line_idx += 1;
        } else if let Some(rhs_rel) = starts_with_keyword_assignment(trimmed, "humanize") {
            let (maybe_spec, next_idx) = parse_humanize_block(
                &lines,
                line_idx,
                t_s + rhs_rel,
                default_humanize,
                None,
                &mut diagnostics,
            );
            if let Some(spec) = maybe_spec {
                default_humanize = spec;
            }
            line_idx = next_idx;
        } else {
            push_diag(
                &mut diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::Syntax,
                make_span(ln.line_num, ln.code, t_s, t_e),
                None,
                format!("unexpected top-level statement '{trimmed}' before '[clip ...]'"),
            );
            line_idx += 1;
        }
    }

    let ticks_per_beat = ctx.time_signature.ticks_per_beat(ctx.ppq);
    let ticks_per_bar = ctx.time_signature.ticks_per_bar(ctx.ppq);

    let mut compiled_clips: Vec<CompiledMidiClip> = Vec::new();
    let mut scale_lock_candidates: Vec<ScaleLockNoteCandidate> = Vec::new();
    let mut seen_clip_ids: BTreeSet<ClipId> = BTreeSet::new();
    let mut occupied_spans: Vec<(ClipId, u32, u64)> = Vec::new();

    while line_idx < lines.len() {
        let hdr_ln = lines[line_idx];
        let (h_s, h_e, h_trimmed) = trimmed_bounds(hdr_ln.code, 0);
        if h_trimmed.is_empty() {
            line_idx += 1;
            continue;
        }

        let clip_header_opt = parse_clip_header(hdr_ln, h_s, h_e, &mut diagnostics);
        line_idx += 1;

        // Find end of this clip's lines (up to next `[clip ...]` at top level).
        let clip_body_start = line_idx;
        let mut brace_depth: u32 = 0;
        while line_idx < lines.len() {
            let (_, _, t) = trimmed_bounds(lines[line_idx].code, 0);
            if brace_depth == 0 && t.starts_with("[clip") {
                break;
            }
            for ch in t.chars() {
                if ch == '{' {
                    brace_depth = brace_depth.saturating_add(1);
                } else if ch == '}' {
                    brace_depth = brace_depth.saturating_sub(1);
                }
            }
            line_idx += 1;
        }
        let clip_body_end = line_idx;

        let Some(clip_header) = clip_header_opt else {
            continue;
        };

        if !seen_clip_ids.insert(clip_header.id.clone()) {
            push_diag(
                &mut diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                clip_header.bars_span,
                Some(clip_header.id.clone()),
                format!("duplicate clip identifier '{}'", clip_header.id),
            );
            continue;
        }

        let new_end_excl =
            u64::from(clip_header.bar_start) + u64::from(clip_header.length_bars);
        if let Some((other_id, other_start, _)) =
            occupied_spans.iter().find(|(_, os, oe)| {
                u64::from(clip_header.bar_start) < *oe && new_end_excl > u64::from(*os)
            })
        {
            let overlap_bar = clip_header.bar_start.max(*other_start);
            push_diag(
                &mut diagnostics,
                ScoreDiagnosticSeverity::Error,
                ScoreDiagnosticKind::InvalidSpan,
                clip_header.bars_span,
                Some(clip_header.id.clone()),
                format!(
                    "clip '{}' overlaps clip '{}' at bar {overlap_bar}",
                    clip_header.id, other_id
                ),
            );
            continue;
        }
        occupied_spans.push((
            clip_header.id.clone(),
            clip_header.bar_start,
            new_end_excl,
        ));

        let mut clip_groove = default_groove.clone();
        let mut clip_humanize = default_humanize;
        let mut clip_mode: Option<ScoreClipMode> = None;
        let mut clip_res = GridResolution::Sixteenth;
        let mut pattern_notes: Vec<ParsedPatternNote> = Vec::new();
        let mut prev_voicing: Option<Vec<Pitch>> = None;

        let pattern_bars = clip_header.loop_bars.unwrap_or(clip_header.length_bars);
        let pattern_duration_ticks = ticks_per_bar.saturating_mul(u64::from(pattern_bars));
        let clip_duration_ticks =
            ticks_per_bar.saturating_mul(u64::from(clip_header.length_bars));

        let mut b_idx = clip_body_start;
        while b_idx < clip_body_end {
            let bln = lines[b_idx];
            let (bt_s, bt_e, b_trim) = trimmed_bounds(bln.code, 0);
            if b_trim.is_empty() {
                b_idx += 1;
                continue;
            }

            if let Some(rhs_rel) = starts_with_keyword_assignment(b_trim, "groove") {
                if let Some(g) = parse_groove_assignment(
                    bln,
                    bt_s + rhs_rel,
                    Some(&clip_header.id),
                    &mut diagnostics,
                ) {
                    clip_groove = g;
                }
                b_idx += 1;
            } else if let Some(rhs_rel) = starts_with_keyword_assignment(b_trim, "humanize") {
                let (maybe_spec, next_b) = parse_humanize_block(
                    &lines[..clip_body_end],
                    b_idx,
                    bt_s + rhs_rel,
                    clip_humanize,
                    Some(&clip_header.id),
                    &mut diagnostics,
                );
                if let Some(spec) = maybe_spec {
                    clip_humanize = spec;
                }
                b_idx = next_b;
            } else if starts_with_mode_keyword(b_trim, "grid") {
                if clip_mode.is_some() {
                    push_diag(
                        &mut diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(bln.line_num, bln.code, bt_s, bt_e),
                        Some(clip_header.id.clone()),
                        "multiple authoring mode blocks inside single clip",
                    );
                    break;
                }
                clip_mode = Some(ScoreClipMode::Grid);
                if let Some((res, slices, next_b)) = collect_braced_mode_body(
                    &lines[..clip_body_end],
                    b_idx,
                    "grid",
                    &clip_header.id,
                    &mut diagnostics,
                ) {
                    clip_res = res;
                    let parsed = parse_grid_body(
                        &slices,
                        &clip_header,
                        res,
                        ctx.time_signature,
                        ctx.ppq,
                        &mut diagnostics,
                    );
                    pattern_notes.extend(parsed);
                    b_idx = next_b;
                } else {
                    b_idx = clip_body_end;
                }
            } else if starts_with_mode_keyword(b_trim, "voicing") {
                if clip_mode.is_some() {
                    push_diag(
                        &mut diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(bln.line_num, bln.code, bt_s, bt_e),
                        Some(clip_header.id.clone()),
                        "multiple authoring mode blocks inside single clip",
                    );
                    break;
                }
                clip_mode = Some(ScoreClipMode::Voicing);
                if let Some((res, slices, next_b)) = collect_braced_mode_body(
                    &lines[..clip_body_end],
                    b_idx,
                    "voicing",
                    &clip_header.id,
                    &mut diagnostics,
                ) {
                    clip_res = res;
                    for (ln_num, code, s_b, e_b) in slices {
                        parse_voicing_line(
                            ln_num,
                            code,
                            s_b,
                            e_b,
                            &clip_header,
                            ctx.time_signature,
                            ticks_per_beat,
                            ticks_per_bar,
                            pattern_bars,
                            pattern_duration_ticks,
                            &mut prev_voicing,
                            &mut pattern_notes,
                            &mut diagnostics,
                        );
                    }
                    b_idx = next_b;
                } else {
                    b_idx = clip_body_end;
                }
            } else if starts_with_mode_keyword(b_trim, "notes") {
                if clip_mode.is_some() {
                    push_diag(
                        &mut diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(bln.line_num, bln.code, bt_s, bt_e),
                        Some(clip_header.id.clone()),
                        "multiple authoring mode blocks inside single clip",
                    );
                    break;
                }
                clip_mode = Some(ScoreClipMode::Notes);
                if let Some((res, slices, next_b)) = collect_braced_mode_body(
                    &lines[..clip_body_end],
                    b_idx,
                    "notes",
                    &clip_header.id,
                    &mut diagnostics,
                ) {
                    clip_res = res;
                    for (ln_num, code, s_b, e_b) in slices {
                        parse_notes_line(
                            ln_num,
                            code,
                            s_b,
                            e_b,
                            &clip_header,
                            ticks_per_beat,
                            ticks_per_bar,
                            pattern_bars,
                            pattern_duration_ticks,
                            &mut pattern_notes,
                            &mut diagnostics,
                        );
                    }
                    b_idx = next_b;
                } else {
                    b_idx = clip_body_end;
                }
            } else {
                // Direct voicing event line (`<bar>.<beat>[+] : ...`) under `[clip ...]`.
                if let Some(existing_mode) = clip_mode
                    && existing_mode != ScoreClipMode::Voicing
                {
                    push_diag(
                        &mut diagnostics,
                        ScoreDiagnosticSeverity::Error,
                        ScoreDiagnosticKind::Syntax,
                        make_span(bln.line_num, bln.code, bt_s, bt_e),
                        Some(clip_header.id.clone()),
                        "unexpected voicing line after another mode block",
                    );
                    b_idx += 1;
                    continue;
                }
                clip_mode = Some(ScoreClipMode::Voicing);
                parse_voicing_line(
                    bln.line_num,
                    bln.code,
                    bt_s,
                    bt_e,
                    &clip_header,
                    ctx.time_signature,
                    ticks_per_beat,
                    ticks_per_bar,
                    pattern_bars,
                    pattern_duration_ticks,
                    &mut prev_voicing,
                    &mut pattern_notes,
                    &mut diagnostics,
                );
                b_idx += 1;
            }
        }

        let resolved_mode = clip_mode.unwrap_or(ScoreClipMode::Notes);

        // Expand `loop_bars` cleanly across `clip_header.length_bars`.
        let mut expanded_notes: Vec<ParsedPatternNote> = Vec::new();
        if clip_header.loop_bars.is_some() && pattern_duration_ticks > 0 {
            let mut cycle_offset: u64 = 0;
            while cycle_offset < clip_duration_ticks {
                for pn in &pattern_notes {
                    let shifted_tick = cycle_offset.saturating_add(pn.rel_tick);
                    if shifted_tick < clip_duration_ticks {
                        expanded_notes.push(ParsedPatternNote {
                            pitch: pn.pitch,
                            rel_tick: shifted_tick,
                            duration_ticks: pn.duration_ticks,
                            velocity: pn.velocity,
                            span: pn.span,
                        });
                    }
                }
                cycle_offset = cycle_offset.saturating_add(pattern_duration_ticks);
            }
        } else {
            expanded_notes = pattern_notes;
        }

        // Canonical sort by `(authored_start_tick, pitch, duration_ticks, velocity)` before NoteId assignment.
        expanded_notes.sort_by_key(|n| (n.rel_tick, n.pitch, n.duration_ticks, n.velocity));

        let mut authored_inputs: Vec<AuthoredNoteInput> = Vec::with_capacity(expanded_notes.len());
        let mut next_id = NoteId::FIRST;
        for en in &expanded_notes {
            let note_id = next_id;
            next_id = next_id.next();
            let authored_tick = Tick::new(en.rel_tick);
            authored_inputs.push(AuthoredNoteInput {
                id: note_id,
                pitch: en.pitch,
                authored_start_tick: authored_tick,
                duration_ticks: en.duration_ticks,
                authored_velocity: en.velocity,
            });
            scale_lock_candidates.push(ScaleLockNoteCandidate {
                clip_id: clip_header.id.clone(),
                clip_bar_start: clip_header.bar_start,
                mode: resolved_mode,
                pitch: en.pitch,
                authored_start_tick: authored_tick,
                duration_ticks: en.duration_ticks,
                span: en.span,
            });
        }

        match humanize_authored_notes(
            authored_inputs,
            clip_header.bar_start,
            clip_header.length_bars,
            resolved_mode,
            clip_groove.as_deref(),
            ctx.ppq,
            clip_humanize,
            ctx.bpm,
            ctx.time_signature,
        )
        .and_then(|compiled_notes| {
            CompiledMidiClip::new(
                clip_header.id.clone(),
                clip_header.name,
                clip_header.bar_start,
                clip_header.length_bars,
                clip_header.loop_bars,
                resolved_mode,
                clip_res,
                clip_groove,
                ctx.ppq,
                clip_humanize,
                compiled_notes,
            )
        }) {
            Ok(clip) => compiled_clips.push(clip),
            Err(err) => {
                push_diag(
                    &mut diagnostics,
                    ScoreDiagnosticSeverity::Error,
                    ScoreDiagnosticKind::InvalidSpan,
                    clip_header.bars_span,
                    Some(clip_header.id),
                    err.to_string(),
                );
            }
        }
    }

    compiled_clips.sort_by(|a, b| a.bar_start.cmp(&b.bar_start).then_with(|| a.id.cmp(&b.id)));

    // 3. Run Scale-Lock validation only when document has zero Error diagnostics.
    if !diagnostics
        .iter()
        .any(|d| d.severity == ScoreDiagnosticSeverity::Error)
    {
        let warnings = validate_scale_lock(
            &scale_lock_candidates,
            ctx.scale,
            ctx.chords,
            ctx.time_signature,
            ctx.ppq,
            ctx.is_percussion,
        );
        diagnostics.extend(warnings);
    }

    ScoreCompileOutput {
        clips: compiled_clips,
        diagnostics,
    }
}
